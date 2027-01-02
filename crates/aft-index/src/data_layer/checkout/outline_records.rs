//! Find the outline in the current publication without decoding graph data.

use super::{CheckoutView, DataError};
use crate::data_layer::content::{complete_rust_outline, is_parsed_language, record_key};
use crate::data_layer::outline::StoredOutline;
use aft_store::checkout::PathRecord;
use aft_store::content::ContentSegment;

impl CheckoutView {
    /// The current path's published record, when the view has seen no edit.
    pub(crate) fn unchanged_record(&self, path: &[u8]) -> Option<&PathRecord> {
        let published = self.published.state.get(path)?;
        let current = self.current_state().get(path)?;
        (current.content == published.content
            && current.language == published.language
            && is_parsed_language(&published.language))
        .then_some(current)
    }

    /// The outline as stored. The caller must still check the file on disk.
    pub(crate) fn outline_symbols(&self, path: &[u8]) -> Result<Option<StoredOutline>, DataError> {
        self.outline_record(path, |record, segment, ordinal| {
            #[cfg(any(test, all(unix, feature = "test-support")))]
            crate::data_layer::outline::note_record_read();
            Ok(segment
                .outline_at(ordinal, record.language == "rust")
                .map_err(DataError::store)?
                .map(|(symbols, surface)| StoredOutline {
                    content: record.content,
                    symbols: match surface {
                        Some(surface) => complete_rust_outline(symbols, &surface),
                        None => symbols,
                    },
                }))
        })
    }

    /// Most counts need no table. A Rust trait may add navigation rows from
    /// the surface that older outline records do not encode themselves.
    pub(crate) fn outline_count(&self, path: &[u8]) -> Result<Option<usize>, DataError> {
        self.outline_record(path, |record, segment, ordinal| {
            let rust = record.language == "rust";
            match segment
                .outline_count_at(ordinal, rust)
                .map_err(DataError::store)?
            {
                Some((count, false)) => Ok(Some(count)),
                Some((_, true)) => Ok(segment
                    .outline_at(ordinal, rust)
                    .map_err(DataError::store)?
                    .and_then(|(symbols, surface)| {
                        Some(complete_rust_outline(symbols, &surface?).len())
                    })),
                None => Ok(None),
            }
        })
    }

    fn outline_record<T>(
        &self,
        path: &[u8],
        read: impl FnOnce(&PathRecord, ContentSegment<'_>, u32) -> Result<Option<T>, DataError>,
    ) -> Result<Option<T>, DataError> {
        let Some(record) = self.unchanged_record(path) else {
            return Ok(None);
        };
        let key = record_key(record.content, &record.language);
        for segment in self.published.segments.iter().rev() {
            let Some(content) = ContentSegment::open(segment).map_err(DataError::store)? else {
                continue;
            };
            if let Some(ordinal) = content.find(key).map_err(DataError::store)? {
                return read(record, content, ordinal);
            }
        }
        Ok(None)
    }
}
