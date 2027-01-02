//! Conversion of extracted content records to call-graph inputs.

use super::super::{content, grammar};
use super::{
    note_source_work, staged_records, ChangeContent, DataError, Extracted, PathTodos,
    RecordedSource, StoredRecords,
};
use crate::callgraph_store::join::{CallgraphBlob, ParseBlob};
use aft_store::content::{ContentRecord, EncodedRecord, RecordBody, RecordKey};
use std::path::Path;
use std::sync::Arc;

/// Decoded inputs move into the resolver and are never stored on a change.
pub(super) enum ChangeInput {
    None,
    Parse(Arc<ParseBlob>),
    Config(Arc<[u8]>),
}

impl Extracted {
    pub(super) fn decode_input(&self) -> Result<ChangeInput, String> {
        match self {
            Self::Parse(_, encoded) => decode_parse(encoded).map(ChangeInput::Parse),
            Self::Config(encoded) => {
                let record = encoded.decode().map_err(|error| error.to_string())?;
                let RecordBody::Config { source } = record.data else {
                    return Err("a configuration record did not contain configuration".into());
                };
                Ok(ChangeInput::Config(source.into()))
            }
            _ => Ok(ChangeInput::None),
        }
    }
}

pub(super) fn decode_parse(encoded: &EncodedRecord) -> Result<Arc<ParseBlob>, String> {
    let record = encoded.decode().map_err(|error| error.to_string())?;
    parse_record(&record).map(Arc::new)
}

pub(super) fn changed_todos<'a>(
    root: &Path,
    path: &[u8],
    change: &ChangeContent,
    stored: impl FnOnce() -> &'a StoredRecords,
) -> Result<PathTodos, DataError> {
    let extracted = change.peek();
    let source = if extracted.is_none() {
        change.source()
    } else {
        None
    };
    // A refresh may have finished between the first lookup and taking the
    // source handle. It publishes the record before clearing the source.
    if let Some(extracted) = extracted.or_else(|| change.peek()) {
        return Ok(match extracted {
            Extracted::Parse(_, record)
            | Extracted::Config(record)
            | Extracted::Markers(record) => {
                note_source_work(root, |work| work.todo_decodes += 1);
                PathTodos::Recorded(record.todos().map_err(DataError::store)?)
            }
            Extracted::GrammarGap(reason) => super::grammar::todo_parse_gap(path, reason),
            Extracted::Nothing | Extracted::ConversionFailed => PathTodos::Unextracted,
        });
    }
    let Some(source) = source else {
        return Ok(PathTodos::Unextracted);
    };
    let key = content::record_key(source.content, &source.language);
    if let Some(todos) = stored().todos(key) {
        note_source_work(root, |work| work.todo_decodes += 1);
        return Ok(PathTodos::Recorded(todos));
    }
    let native = crate::data_layer::vectors::native_path(path).unwrap_or_default();
    let Some(bytes) = source.bytes(root) else {
        return Ok(PathTodos::Changed);
    };
    Ok(
        match content::source_todos(&bytes, &source.language, &native) {
            Ok(todos) => PathTodos::Recorded(todos),
            Err(error) => grammar::reason(&error).map_or(PathTodos::Unextracted, |reason| {
                super::grammar::todo_parse_gap(path, &reason)
            }),
        },
    )
}

pub(super) fn parse_record(record: &ContentRecord) -> Result<ParseBlob, String> {
    match content::blob_from_record(record).map_err(|error| error.to_string())? {
        CallgraphBlob::Parse(parse) => Ok(parse),
        _ => Err("a parsed content record did not produce a parse".into()),
    }
}

pub(super) fn warn_conversion_failure(path: &str, reason: &str) {
    tracing::warn!(path = %path, error = %reason, "call-graph extraction failed");
}

/// The staging table saves only whether conversion worked. Read back the
/// reason for a failed record, including when resuming an interrupted build.
pub(super) fn staged_failure(
    records: &staged_records::StagedRecords,
    at: staged_records::StagedAt,
    path: &str,
) -> String {
    let Some(record) = records.encoded(at, path) else {
        return "could not read the failed staged record".into();
    };
    record
        .decode()
        .map_err(|error| error.to_string())
        .and_then(|record| parse_record(&record))
        .err()
        .unwrap_or_else(|| "the staging table recorded a failed conversion".into())
}

/// What the call graph reads from a changed file. As in a cold build, a
/// file whose record cannot be converted has no parse.
pub(super) fn extract_recorded(
    source: &RecordedSource,
    bytes: &[u8],
    stored: &StoredRecords,
) -> (Extracted, ChangeInput) {
    let key = content::record_key(source.content, &source.language);
    if let Some(record) = stored.record(key) {
        // The stored record already includes config TODOs. The key's
        // language includes the grammar that read them.
        if let Ok(extracted) = try_convert_recorded(key, &record) {
            return extracted;
        }
    }
    let path = crate::data_layer::vectors::native_path(&source.path).unwrap_or_default();
    let mut extracted = match grammar::extract(bytes, &source.language, &path) {
        Ok(record) => record,
        Err(error) => {
            return (
                grammar::reason(&error).map_or(Extracted::Nothing, Extracted::GrammarGap),
                ChangeInput::None,
            );
        }
    };
    if let Ok(path) = std::str::from_utf8(&source.path) {
        // Without them a configuration file's TODOs are reported unread.
        let _ = content::add_config_markers(&mut extracted, path, bytes);
    }
    convert_recorded(&source.path, key, &extracted)
}

fn convert_recorded(
    path: &[u8],
    key: RecordKey,
    record: &ContentRecord,
) -> (Extracted, ChangeInput) {
    try_convert_recorded(key, record).unwrap_or_else(|reason| {
        warn_conversion_failure(&String::from_utf8_lossy(path), &reason);
        (Extracted::ConversionFailed, ChangeInput::None)
    })
}

fn try_convert_recorded(
    key: RecordKey,
    record: &ContentRecord,
) -> Result<(Extracted, ChangeInput), String> {
    Ok(match &record.data {
        RecordBody::Config { source } => (
            Extracted::Config(Arc::new(EncodedRecord::of(record))),
            ChangeInput::Config(Arc::from(source.as_slice())),
        ),
        RecordBody::Markers => (
            Extracted::Markers(Arc::new(EncodedRecord::of(record))),
            ChangeInput::None,
        ),
        RecordBody::Parsed { .. } => {
            let parse = Arc::new(parse_record(record)?);
            (
                Extracted::Parse(
                    key.digest().to_string(),
                    Arc::new(EncodedRecord::of(record)),
                ),
                ChangeInput::Parse(parse),
            )
        }
    })
}

#[cfg(test)]
mod tests;
