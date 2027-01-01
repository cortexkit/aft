mod metadata;
mod page;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod raster;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use pdf_oxide::PdfDocument;

use crate::process::recover_pdf as recover;
use crate::{DocumentError, DocumentText, Format, GapKind, Limits, Locator, PartKind, TextBuilder};

pub fn read(bytes: &[u8], limits: &Limits) -> Result<DocumentText, DocumentError> {
    // Leave room for the last page and for sending the answer back to AFT.
    let deadline = Instant::now() + (crate::process::DOCUMENT_TIMEOUT - Duration::from_secs(4));
    read_until(bytes, limits, deadline)
}

fn read_until(
    bytes: &[u8],
    limits: &Limits,
    deadline: Instant,
) -> Result<DocumentText, DocumentError> {
    if bytes.len() as u64 > limits.file_bytes {
        return Err(DocumentError::FileTooLarge {
            limit: limits.file_bytes,
        });
    }
    let (doc, count) = recover(|| {
        let doc = PdfDocument::from_bytes(bytes.to_vec()).map_err(|error| match error {
            pdf_oxide::Error::EncryptedPdf => DocumentError::Protected,
            _ => damaged("PDF header or cross-reference table"),
        })?;
        // The library authenticates with the standard empty opening password
        // on initialization. A PDF that still needs a password is not read.
        if !doc.is_authenticated() && doc.is_encrypted() {
            return Err(DocumentError::Protected);
        }
        let count = doc.page_count().map_err(|_| damaged("PDF page tree"))?;
        let count = u32::try_from(count).map_err(|_| damaged("PDF page count"))?;
        Ok((doc, count))
    })
    .ok_or_else(|| damaged("PDF open"))??;

    let mut labels = recover(|| metadata::Labels::read(&doc)).unwrap_or_default();
    let mut headings = recover(|| metadata::headings(&doc, count, deadline)).unwrap_or_default();
    let forms = recover(|| metadata::Forms::read(&doc)).unwrap_or_default();
    let title = recover(|| metadata::title(&doc)).flatten();
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut unpacked = limits.unpacked_bytes;
    let mut unreadable = HashSet::new();
    let mut read_any = false;
    let mut stopped = false;
    for index in 0..count {
        if out.is_full() || Instant::now() >= deadline {
            out.cut();
            stopped = true;
            break;
        }
        let index = index as usize;
        let label = labels.get(index);
        let locator = Locator::Page {
            number: index as u32 + 1,
        };
        let result = recover(|| page::read(&doc, index, &forms, &mut unpacked, &mut unreadable));
        out.begin(PartKind::Page, &label, None, 1, locator.clone());
        match result {
            Some(Ok(page)) => {
                read_any = true;
                if page.without_text {
                    out.gap(GapKind::PageWithoutText, Some(label), 1);
                }
                page::write(
                    page.lines,
                    headings.remove(&index).unwrap_or_default(),
                    locator,
                    &mut out,
                );
            }
            Some(Err(page::Error::Budget)) => {
                return Err(DocumentError::UnpacksTooLarge {
                    limit: limits.unpacked_bytes,
                });
            }
            Some(Err(page::Error::Unreadable)) | None => {
                out.gap(GapKind::UnreadPart, Some(label), 1);
            }
        }
    }
    if !read_any && !stopped && !out.is_full() {
        return Err(damaged("PDF pages"));
    }
    Ok(out.finish(Format::Pdf, title))
}

fn damaged(what: &str) -> DocumentError {
    DocumentError::Damaged { what: what.into() }
}
