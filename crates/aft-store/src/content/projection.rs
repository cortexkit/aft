//! Read just the parts of a content record needed for graph projection.

use super::codec::Decoder;
use super::{
    ContentRecord, DecodeError, Reference, Symbol, decode_body, decode_entries, decode_outline,
    decode_surface, parsed_parts,
};

/// A file's symbol rows and the entry-point names used by the call graph.
#[derive(Debug)]
pub struct CallSymbols {
    pub language: String,
    pub symbols: Vec<Symbol>,
    pub entry_point_symbols: Vec<String>,
}

impl ContentRecord {
    /// Symbol rows from the surface alone, without reading the packed body.
    /// Config and marker records have no rows.
    ///
    /// # Errors
    ///
    /// When the surface cannot be decoded.
    pub fn call_symbols_of(surface: &[u8]) -> Result<Option<CallSymbols>, DecodeError> {
        let mut head = Decoder::new(surface)?;
        let language = head.string()?;
        head.str()?;
        let kind = head.byte()?;
        let Some(parts) = parsed_parts(&mut head, kind)? else {
            return Ok(None);
        };
        let mut surface = decode_surface(&mut head, false)?;
        if parts.entries {
            decode_entries(&mut head, &mut surface)?;
        }
        head.finish()?;
        Ok(Some(CallSymbols {
            language,
            symbols: surface.symbols,
            entry_point_symbols: surface.entry_point_symbols,
        }))
    }

    /// Reference rows from the body of a parsed record. The other body
    /// fields need not be materialized to project a file's calls.
    ///
    /// # Errors
    ///
    /// When the body's reference rows or the surrounding fields are malformed.
    pub fn call_references_of(body: &[u8]) -> Result<Vec<Reference>, DecodeError> {
        Ok(decode_body(&mut Decoder::new(body)?, false, true)?.references)
    }

    /// Dead-code syntax facts. The header tells us whether an outline
    /// precedes the facts; none of the preceding rows need to be kept.
    ///
    /// # Errors
    ///
    /// When the header or body cannot be decoded.
    pub fn dead_code_facts_of<'a>(
        surface: &[u8],
        body: &'a [u8],
    ) -> Result<Option<&'a [u8]>, DecodeError> {
        let mut head = Decoder::new(surface)?;
        head.str()?;
        head.str()?;
        let kind = head.byte()?;
        let Some(parts) = parsed_parts(&mut head, kind)? else {
            return Ok(None);
        };
        let mut tail = Decoder::new(body)?;
        decode_body(&mut tail, false, false)?;
        if parts.outline {
            decode_outline(&mut tail, false)?;
        }
        let facts = parts.dead_code.then(|| tail.blob()).transpose()?;
        if parts.static_dispatch {
            tail.blob()?;
        }
        if parts.rust_scopes {
            tail.blob()?;
        }
        tail.finish()?;
        Ok(facts)
    }
}
