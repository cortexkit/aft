use std::ops::Range;

use super::EditRefusal;

/// Byte edits in one original XML part. Insertions at the same offset are
/// written in plan order; overlapping replacements are never rebased.
#[derive(Default)]
pub(crate) struct Patches(Vec<(Range<usize>, String)>);

impl Patches {
    pub(crate) fn replace(&mut self, range: Range<usize>, text: String) {
        self.0.push((range, text));
    }

    pub(crate) fn apply(mut self, xml: &[u8], limit: u64) -> Result<Vec<u8>, EditRefusal> {
        self.0.sort_by_key(|(range, _)| (range.start, range.end));
        let mut size = xml.len();
        let mut last = 0;
        for (range, value) in &self.0 {
            if range.start < last || range.start > range.end || range.end > xml.len() {
                return Err(EditRefusal::ProofStructure);
            }
            size = size
                .checked_sub(range.len())
                .and_then(|n| n.checked_add(value.len()))
                .ok_or(EditRefusal::Limit)?;
            last = range.end;
        }
        if size as u64 > limit {
            return Err(EditRefusal::Limit);
        }
        let mut out = Vec::with_capacity(size);
        let mut last = 0;
        for (range, value) in self.0 {
            out.extend_from_slice(&xml[last..range.start]);
            out.extend_from_slice(value.as_bytes());
            last = range.end;
        }
        out.extend_from_slice(&xml[last..]);
        Ok(out)
    }
}

/// Escape new text, without interpreting Markdown or changing surrounding XML.
pub(crate) fn escape(text: &str) -> Result<std::borrow::Cow<'_, str>, EditRefusal> {
    if text.chars().any(|ch| !matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')) {
        return Err(EditRefusal::UnsupportedStructure);
    }
    Ok(quick_xml::escape::escape(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_every_byte_outside_edited_ranges() {
        let xml = b"<p odd = 'spacing'>one<!-- leave -->two</p>";
        let mut patches = Patches::default();
        let at = b"<p odd = 'spacing'>one<!-- leave -->".len();
        patches.replace(at..at + 3, escape("a&b").unwrap().into_owned());
        assert_eq!(
            patches.apply(xml, 100).unwrap(),
            b"<p odd = 'spacing'>one<!-- leave -->a&amp;b</p>"
        );
    }

    #[test]
    fn rejects_overlapping_patches() {
        let mut patches = Patches::default();
        patches.replace(1..3, String::new());
        patches.replace(2..4, String::new());
        assert_eq!(
            patches.apply(b"12345", 100),
            Err(EditRefusal::ProofStructure)
        );
    }
}
