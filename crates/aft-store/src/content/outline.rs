//! Read outline rows or their count without building unrelated body data.

use super::{ContentReadError, ContentSegment, DecodeError, Decoder, OutlineSymbol, Surface};
use super::{decode_body, decode_outline, decode_surface, parsed_parts, walk_outline};

impl ContentSegment<'_> {
    /// The parser's outline, and Rust's surface, for finishing trait members.
    ///
    /// # Errors
    ///
    /// When the record cannot be read or decoded.
    pub fn outline_at(
        &self,
        ordinal: u32,
        rust: bool,
    ) -> Result<Option<(Vec<OutlineSymbol>, Option<Surface>)>, ContentReadError> {
        let surface = self.surface(ordinal)?;
        let Some(mut head) = outline_header(&surface)? else {
            return Ok(None);
        };
        let body = self.body(ordinal)?;
        let mut tail = outline_rows(&body)?;
        let symbols = decode_outline(&mut tail, true)?;
        let surface = (rust && symbols.iter().any(|symbol| symbol.kind == "interface"))
            .then(|| decode_surface(&mut head, true))
            .transpose()?;
        Ok(Some((symbols, surface)))
    }

    /// Counts rows without allocating a row table or copying its strings.
    /// For Rust records declaring a trait, the caller must also account for
    /// the trait members reconstructed from the surface.
    ///
    /// # Errors
    ///
    /// When the record cannot be read or decoded.
    pub fn outline_count_at(
        &self,
        ordinal: u32,
        rust: bool,
    ) -> Result<Option<(usize, bool)>, ContentReadError> {
        if outline_header(&self.surface(ordinal)?)?.is_none() {
            return Ok(None);
        }
        let body = self.body(ordinal)?;
        let mut tail = outline_rows(&body)?;
        let mut rows = 0;
        let mut traits = false;
        walk_outline(&mut tail, false, |kind| {
            rows += 1;
            traits |= rust && kind == "interface";
        })?;
        Ok(Some((rows, traits)))
    }
}

fn outline_header(surface: &[u8]) -> Result<Option<Decoder<'_>>, DecodeError> {
    let mut head = Decoder::new(surface)?;
    head.str()?;
    head.str()?;
    let kind = head.byte()?;
    Ok(parsed_parts(&mut head, kind)?
        .is_some_and(|parts| parts.outline)
        .then_some(head))
}

fn outline_rows(body: &[u8]) -> Result<Decoder<'_>, DecodeError> {
    let mut tail = Decoder::new(body)?;
    decode_body(&mut tail, false, false)?;
    Ok(tail)
}
