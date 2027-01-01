use mail_parser::{
    decoders::{base64::base64_decode, quoted_printable::quoted_printable_decode},
    Address, Encoding, HeaderName, Message, MessageParser, MessagePart, MimeHeaders, PartType,
};
use std::collections::HashSet;

use crate::{DocumentError, DocumentText, Format, GapKind, Limits, Locator, PartKind, TextBuilder};

pub fn read(format: Format, bytes: &[u8], limits: &Limits) -> Result<DocumentText, DocumentError> {
    let mbox = format == Format::Mailbox;
    let parser = MessageParser::new()
        .default_header_ignore()
        .with_mime_headers()
        .header_raw(HeaderName::Date)
        .header_text(HeaderName::Subject)
        .header_address(HeaderName::From)
        .header_address(HeaderName::To)
        .header_address(HeaderName::Cc);
    let mut budget = limits.unpacked_bytes;
    let mut text = TextBuilder::new(limits.text_bytes);
    let mut title = None;
    let mut readable = false;
    let mut protected = false;
    let mut number = 0;
    let mailbox = messages(bytes);
    if mbox && !bytes.starts_with(b"From ") {
        return Err(damaged());
    }
    let mut source: Box<dyn Iterator<Item = (usize, usize, &[u8])>> = if mbox {
        Box::new(mailbox)
    } else {
        let raw = crate::format::email_headers(bytes);
        Box::new(std::iter::once((0, bytes.len() - raw.len(), raw)))
    };
    while !text.is_full() {
        let Some((offset, header, raw)) = source.next() else {
            break;
        };
        number += 1;
        let root = match parse_message(&parser, raw, &mut budget, limits.unpacked_bytes) {
            Ok(message) => message,
            Err(DocumentError::UnpacksTooLarge { .. }) if mbox => {
                text.cut();
                return Ok(text.finish(format, title));
            }
            Err(_) if mbox => {
                text.gap(GapKind::UnreadPart, Some(message_label(number)), 1);
                continue;
            }
            Err(error) => return Err(error),
        };
        if !mbox {
            title = root
                .subject()
                .filter(|value| value.len() < limits.text_bytes)
                .map(str::to_owned);
        }
        if encrypted(&root) {
            protected = true;
            text.gap(GapKind::Attachment, None, 1);
        } else {
            readable = true;
            render_tree(&root, &mut text, mbox.then_some(number), offset, header);
        }
    }
    if !readable {
        return Err(if protected {
            DocumentError::Protected
        } else {
            damaged()
        });
    }
    Ok(text.finish(format, title))
}

fn parse_message<'a>(
    parser: &MessageParser,
    raw: &'a [u8],
    budget: &mut u64,
    limit: u64,
) -> Result<Message<'a>, DocumentError> {
    // MIME transfer decoding cannot increase the size. Allow for a charset
    // conversion into UTF-8 (including invalid code units replaced with U+FFFD).
    *budget = budget
        .checked_sub((raw.len() as u64).saturating_mul(3))
        .ok_or(DocumentError::UnpacksTooLarge { limit })?;
    guard_mime(parser, raw, budget, limit)?;
    std::panic::catch_unwind(|| parser.parse(raw))
        .map_err(|_| damaged())?
        .ok_or_else(damaged)
}

fn damaged() -> DocumentError {
    DocumentError::Damaged {
        what: "email message".into(),
    }
}

// Borrow each message directly from the input. The mbox escape is removed from
// displayed lines; copying a message just to remove an escape can double memory.
fn messages(bytes: &[u8]) -> impl Iterator<Item = (usize, usize, &[u8])> {
    let mut lines = bytes.split_inclusive(|&byte| byte == b'\n');
    let mut offset = 0;
    let mut envelope = None;
    let mut after_empty = true;
    std::iter::from_fn(move || {
        for line in lines.by_ref() {
            let start = offset;
            offset += line.len();
            // Some writers leave body lines starting with "From " unescaped.
            // Require both a paragraph boundary and recognizable mail headers.
            let candidate = after_empty && line.starts_with(b"From ");
            after_empty = matches!(line, b"\n" | b"\r\n");
            if !candidate {
                continue;
            }
            let Some(prefix) = header_prefix(&bytes[offset..]) else {
                continue;
            };
            if let Some((old, header)) = envelope.replace((start, offset + prefix)) {
                return Some((old, header, &bytes[header..start]));
            }
        }
        envelope
            .take()
            .map(|(old, header)| (old, header, &bytes[header..]))
    })
}

fn header_prefix(bytes: &[u8]) -> Option<usize> {
    if crate::format::is_header(bytes) {
        return Some(0);
    }
    if bytes.starts_with(b">From ") {
        let prefix = bytes.iter().position(|&byte| byte == b'\n')? + 1;
        if crate::format::is_header(&bytes[prefix..]) {
            return Some(prefix);
        }
    }
    None
}

fn message_label(number: usize) -> String {
    format!("message {number}")
}

fn guard_mime(
    parser: &MessageParser,
    raw: &[u8],
    budget: &mut u64,
    limit: u64,
) -> Result<(), DocumentError> {
    // An empty RFC 5322 header section starts with a newline. A binary file
    // or an arbitrary line without a separator is not an email message.
    let headerless = raw.starts_with(b"\n") || raw.starts_with(b"\r\n");
    if !crate::format::is_header(raw) && !headerless {
        return Err(damaged());
    }
    mime_structure(parser, raw, budget, limit, 0).map(|_| ())
}

fn mime_structure(
    parser: &MessageParser,
    raw: &[u8],
    budget: &mut u64,
    limit: u64,
    depth: usize,
) -> Result<u64, DocumentError> {
    // The MIME tree is built by the library before we can render any of it.
    // Count structure without allocating that tree, including inside attached
    // encoded messages where the headers aren't visible in the original bytes.
    if depth > 3 {
        return Err(damaged());
    }
    let mut mime = 0;
    let mut offset = 0;
    let mut block = 0;
    let mut inspect = false;
    let mut digest = false;
    let mut boundaries = HashSet::new();
    let mut pending = None;
    for wire_line in raw.split_inclusive(|&byte| byte == b'\n') {
        let line = wire_line.trim_ascii_end();
        let start = offset;
        offset += wire_line.len();
        let boundary = line.strip_prefix(b"--").is_some_and(|key| {
            boundaries.contains(key)
                || key
                    .strip_suffix(b"--")
                    .is_some_and(|key| boundaries.contains(key))
        });
        if let Some((at, encoding)) = pending {
            if !boundary {
                continue;
            }
            inspect_encoded(parser, &raw[at..start], encoding, budget, limit, depth)?;
            pending = None;
        }
        if boundary {
            // multipart/digest also allows implicit message/rfc822 children.
            mime += 1;
            block = offset;
            inspect = false;
        } else if line.is_empty() {
            if inspect {
                if let Some(headers) = parser.parse_headers(&raw[block..offset]) {
                    let part = headers.root_part();
                    let content_type = part.content_type();
                    if let Some(kind) = content_type {
                        if kind.ctype().eq_ignore_ascii_case("multipart") {
                            if let Some(key) = kind.attribute("boundary") {
                                boundaries.insert(key.as_bytes().to_vec());
                            }
                            digest |= kind.subtype() == Some("digest");
                        }
                    }
                    let is_message = part.is_content_type("message", "rfc822")
                        || part.is_content_type("message", "global")
                        || content_type.is_none() && digest;
                    if is_message {
                        match headers
                            .header(HeaderName::ContentTransferEncoding)
                            .and_then(|value| value.as_text())
                        {
                            Some(value) if value.eq_ignore_ascii_case("base64") => {
                                pending = Some((offset, Encoding::Base64))
                            }
                            Some(value) if value.eq_ignore_ascii_case("quoted-printable") => {
                                pending = Some((offset, Encoding::QuotedPrintable))
                            }
                            _ => {}
                        }
                    }
                }
            }
            block = offset;
            inspect = false;
        } else if let Some(colon) = line.iter().position(|&byte| byte == b':') {
            let key = line[..colon].trim_ascii();
            if key.eq_ignore_ascii_case(b"content-type") {
                mime += 1;
                inspect = true;
            } else if key.eq_ignore_ascii_case(b"content-transfer-encoding") {
                inspect = true;
            }
        }
        if mime > 256 {
            return Err(damaged());
        }
    }
    if let Some((at, encoding)) = pending {
        inspect_encoded(parser, &raw[at..], encoding, budget, limit, depth)?;
    }
    Ok(mime)
}

fn inspect_encoded(
    parser: &MessageParser,
    encoded: &[u8],
    encoding: Encoding,
    budget: &mut u64,
    limit: u64,
    depth: usize,
) -> Result<(), DocumentError> {
    if encoded.len() as u64 > *budget {
        return Err(DocumentError::UnpacksTooLarge { limit });
    }
    let decoded = match encoding {
        Encoding::Base64 => base64_decode(encoded),
        Encoding::QuotedPrintable => quoted_printable_decode(encoded),
        Encoding::None => return Ok(()),
    };
    if let Some(decoded) = decoded {
        let children = mime_structure(parser, &decoded, budget, limit, depth + 1)?;
        // The library owns a copy of the encoded message's decoded bytes for
        // each nested message sharing that buffer, plus converted body text.
        let produced = (decoded.len() as u64).saturating_mul(4 + children);
        *budget = budget
            .checked_sub(produced)
            .ok_or(DocumentError::UnpacksTooLarge { limit })?;
    }
    Ok(())
}

fn plain_and_html(message: &Message<'_>) -> (bool, bool) {
    let plain = message
        .text_bodies()
        .any(|part| matches!(&part.body, PartType::Text(body) if !body.trim().is_empty()));
    let html = message
        .html_bodies()
        .any(|part| matches!(&part.body, PartType::Html(body) if !body.trim().is_empty()));
    (plain, html)
}

fn inline_text(part: &MessagePart<'_>) -> bool {
    let disposition = part.content_disposition();
    if disposition.is_some_and(|kind| kind.is_attachment())
        || (part.attachment_name().is_some() && !disposition.is_some_and(|kind| kind.is_inline()))
    {
        return false;
    }
    match part.content_type() {
        None => matches!(part.body, PartType::Text(_) | PartType::Html(_)),
        Some(kind) => {
            kind.ctype().eq_ignore_ascii_case("text")
                && (matches!(kind.subtype(), Some("plain" | "html"))
                    || matches!(part.body, PartType::Text(_) | PartType::Html(_))
                    || disposition.is_some_and(|kind| kind.is_inline()))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Preference {
    Empty,
    Unreadable,
    /// Text in a form that isn't meant for reading, such as the calendar
    /// entry beside an invitation.
    Other,
    Html,
    Plain,
}

fn body_parts(message: &Message<'_>, id: usize, out: &mut Vec<(usize, Preference)>) -> Preference {
    let Some(part) = message.parts.get(id) else {
        return Preference::Empty;
    };
    if let PartType::Multipart(children) = &part.body {
        if part
            .content_disposition()
            .is_some_and(|kind| kind.is_attachment())
        {
            return Preference::Empty;
        }
        if part.is_content_type("multipart", "alternative") {
            // These children represent the same content. In other multipart
            // containers, even adjacent plain and HTML bodies are independent.
            let mut best = Preference::Empty;
            let mut preferred = Vec::new();
            for &child in children {
                let mut candidate = Vec::new();
                let score = body_parts(message, child as usize, &mut candidate);
                if score > best {
                    best = score;
                    preferred = candidate;
                }
            }
            out.extend(preferred);
            return best;
        }
        return children.iter().fold(Preference::Empty, |best, &child| {
            best.max(body_parts(message, child as usize, out))
        });
    }
    if !inline_text(part) {
        return Preference::Empty;
    }
    let unknown_encoding = part.content_transfer_encoding().is_some_and(|value| {
        !["7bit", "8bit", "binary", "base64", "quoted-printable"]
            .iter()
            .any(|encoding| value.trim().eq_ignore_ascii_case(encoding))
    });
    let score = if part.is_encoding_problem || unknown_encoding {
        Preference::Unreadable
    } else {
        match &part.body {
            PartType::Text(body) if !body.trim().is_empty() => match part.content_type() {
                Some(kind)
                    if kind
                        .subtype()
                        .is_some_and(|name| !name.eq_ignore_ascii_case("plain")) =>
                {
                    Preference::Other
                }
                _ => Preference::Plain,
            },
            PartType::Html(body) if !body.trim().is_empty() => Preference::Html,
            PartType::Text(_) | PartType::Html(_) => Preference::Empty,
            _ => Preference::Unreadable,
        }
    };
    if score != Preference::Empty {
        out.push((id, score));
    }
    score
}

fn encrypted(message: &Message<'_>) -> bool {
    let (plain, html) = plain_and_html(message);
    if plain || html {
        return !html
            && message
                .text_bodies()
                .filter_map(|part| match &part.body {
                    PartType::Text(body) if !body.trim().is_empty() => Some(body.trim()),
                    _ => None,
                })
                .all(|body| body.starts_with("-----BEGIN PGP MESSAGE-----"));
    }
    message.parts.iter().any(|part| {
        part.content_type().is_some_and(|mime| {
            part.is_content_type("multipart", "encrypted")
                || part.is_content_type("application", "pgp-encrypted")
                || ((part.is_content_type("application", "pkcs7-mime")
                    || part.is_content_type("application", "x-pkcs7-mime"))
                    && mime
                        .attribute("smime-type")
                        .is_none_or(|value| value.eq_ignore_ascii_case("enveloped-data")))
        })
    })
}

fn render_tree(
    root: &Message<'_>,
    text: &mut TextBuilder,
    number: Option<usize>,
    offset: usize,
    header: usize,
) {
    let mut stack = vec![(root, offset, header, None, true)];
    while let Some((message, offset, base, encoded_at, is_root)) = stack.pop() {
        if text.is_full() {
            break;
        }
        if encrypted(message) {
            text.gap(GapKind::Attachment, None, 1);
            continue;
        }
        let label = if is_root {
            number.map_or_else(|| "message".into(), message_label)
        } else {
            "attached message".into()
        };
        render(message, text, number.is_some(), offset, label);
        // Push children in reverse to preserve the order of MIME parts.
        for part in message.parts.iter().rev() {
            if let Some(child) = part.message() {
                let offset = encoded_at.unwrap_or(base + part.offset_body as usize);
                let encoded_at = encoded_at
                    .or_else(|| (!matches!(part.encoding, Encoding::None)).then_some(offset));
                stack.push((child, offset, base, encoded_at, false));
            }
        }
    }
}

fn render(message: &Message<'_>, text: &mut TextBuilder, mbox: bool, offset: usize, label: String) {
    let date = message
        .header_raw(HeaderName::Date)
        .map(str::trim)
        .unwrap_or("");
    let subject = message.subject().unwrap_or("");
    let from = addresses(message.from(), text.remaining());
    if date
        .len()
        .saturating_add(from.len())
        .saturating_add(subject.len())
        >= text.remaining()
    {
        text.cut();
        return;
    }
    let detail = [date, from.as_str(), subject]
        .into_iter()
        .filter(|field| !field.is_empty())
        .collect::<Vec<_>>()
        .join(" — ")
        .replace(['\r', '\n'], " ");
    text.begin(
        PartKind::Message,
        &label,
        (mbox && !detail.is_empty()).then_some(&detail),
        1,
        Locator::Message {
            offset: offset as u64,
        },
    );
    for (name, value) in [
        ("From", from),
        ("To", addresses(message.to(), text.remaining())),
        ("Cc", addresses(message.cc(), text.remaining())),
        ("Date", date.into()),
        ("Subject", subject.into()),
    ] {
        if !value.is_empty() && !text.line(&format!("{name}: {value}")) {
            return;
        }
    }
    text.space();
    let mut bodies = Vec::new();
    body_parts(message, 0, &mut bodies);
    for (id, score) in bodies {
        let part = &message.parts[id];
        if score == Preference::Unreadable {
            let kind = if part.is_content_type("text", "html") {
                "text/html"
            } else if part.is_content_type("text", "plain") {
                "text/plain"
            } else {
                "text"
            };
            text.gap(
                GapKind::UnreadPart,
                Some(format!("{label}, MIME part {} ({kind})", id + 1)),
                1,
            );
            continue;
        }
        match &part.body {
            PartType::Text(body) => {
                for line in body.lines() {
                    let line = if mbox
                        && matches!(part.encoding, Encoding::None)
                        && line.starts_with('>')
                        && line.trim_start_matches('>').starts_with("From ")
                    {
                        &line[1..]
                    } else {
                        line
                    };
                    if !text.line(line) {
                        return;
                    }
                }
            }
            PartType::Html(body) => crate::html::to_markdown(body, text, Some(&label)),
            _ => unreachable!("a readable body is plain text or HTML"),
        }
    }
    let mut attachments = message
        .attachments()
        .filter(|part| !inline_text(part))
        .peekable();
    if attachments.peek().is_some() {
        text.space();
        text.line("Attachments:");
        for part in attachments {
            if text.is_full() {
                return;
            }
            let name = part.attachment_name().unwrap_or("(unnamed)");
            let mime = part.content_type();
            let kind = mime.map_or("application", |mime| mime.c_type.as_ref());
            let subtype = mime
                .and_then(|mime| mime.c_subtype.as_deref())
                .unwrap_or("octet-stream");
            if name
                .len()
                .saturating_add(kind.len())
                .saturating_add(subtype.len())
                >= text.remaining()
            {
                text.cut();
                return;
            }
            let size = if part.is_message() && matches!(part.encoding, Encoding::None) {
                part.offset_end.saturating_sub(part.offset_body) as usize
            } else {
                part.len()
            };
            if !part.is_message() {
                text.gap(GapKind::Attachment, Some(label.clone()), 1);
            }
            if !text.line(&format!("- {name} ({kind}/{subtype}, {size} bytes)")) {
                return;
            }
        }
    }
}

fn addresses(address: Option<&Address<'_>>, limit: usize) -> String {
    let mut out = String::new();
    let Some(address) = address else {
        return out;
    };
    for entry in address.iter() {
        let name = entry.name.as_deref().unwrap_or("");
        let email = entry.address.as_deref().unwrap_or("");
        if out
            .len()
            .saturating_add(name.len())
            .saturating_add(email.len())
            .saturating_add(5)
            > limit
        {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(name);
        if name.is_empty() {
            out.push_str(email);
        } else if !email.is_empty() {
            out.push_str(" <");
            out.push_str(email);
            out.push('>');
        }
    }
    out
}
