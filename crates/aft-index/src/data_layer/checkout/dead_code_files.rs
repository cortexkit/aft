//! File reads for a dead-code view, preferring refreshed data to the publication.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use aft_store::content::{CallSymbols, ContentRecord, EncodedRecord};

use super::{FileResolution, ParseBlob, PathKind, ViewGraphFiles};
use crate::callgraph_store::join::dispatch::declared::DeclaredMethods;
use crate::callgraph_store::join::BlobRef;
use crate::data_layer::dead_code_graph::CallGraphFiles;

impl ViewGraphFiles<'_> {
    /// Only changed files need their own record; other refreshed files
    /// still use the publication's parse.
    fn refreshed_parse(&self, path: &str) -> Option<&EncodedRecord> {
        self.refreshed?.records.get(path).map(Arc::as_ref)
    }
}

impl CallGraphFiles for ViewGraphFiles<'_> {
    fn is_regular_file(&self, path: &str) -> bool {
        self.state
            .get(path.as_bytes())
            .is_some_and(|record| record.kind != PathKind::Symlink)
    }

    fn has_file(&self, path: &str) -> bool {
        match self.refreshed {
            Some(refreshed) if refreshed.removed.contains(path) => false,
            Some(refreshed) if refreshed.replaced.contains_key(path) => true,
            _ => self.published.has_parsed_file(path),
        }
    }

    fn paths(&self) -> Vec<String> {
        let mut paths = self
            .published
            .parsed_files()
            .map(|(path, _)| path.to_string())
            .collect::<BTreeSet<_>>();
        if let Some(refreshed) = self.refreshed {
            for path in &refreshed.removed {
                paths.remove(path);
            }
            paths.extend(refreshed.replaced.keys().cloned());
        }
        paths.into_iter().collect()
    }

    fn parse(&self, path: &str) -> Result<Arc<ParseBlob>, String> {
        if let Some(record) = self.refreshed_parse(path) {
            return super::conversion::decode_parse(record)
                .map_err(|error| format!("{path}: changed content record: {error}"));
        }
        self.published
            .parse_of(path)
            .map(|(_, parse)| parse)
            .ok_or_else(|| format!("no stored parse for {path}"))
    }

    fn call_symbols(&self, path: &str) -> Result<CallSymbols, String> {
        if let Some(record) = self.refreshed_parse(path) {
            return ContentRecord::call_symbols_of(&record.surface)
                .map_err(|error| format!("{path}: changed content record: {error}"))?
                .ok_or_else(|| format!("{path}: its changed record is not a parse"));
        }
        self.published.call_symbols_of(path)
    }

    fn call_references(&self, path: &str) -> Result<Cow<'_, [BlobRef]>, String> {
        if let Some(record) = self.refreshed_parse(path) {
            let references = ContentRecord::call_references_of(&record.body)
                .map_err(|error| format!("{path}: changed content record: {error}"))?;
            return references
                .into_iter()
                .map(|reference| {
                    crate::data_layer::content::blob_reference(reference)
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Cow::Owned);
        }
        self.published.call_references_of(path).map(Cow::Owned)
    }

    fn resolution(&self, path: &str) -> Result<Arc<FileResolution>, String> {
        if let Some(file) = self
            .refreshed
            .and_then(|refreshed| refreshed.replaced.get(path))
        {
            return Ok(Arc::new(file.resolution.decode(path)));
        }
        self.published
            .resolution_of(path)
            .map(Arc::new)
            .ok_or_else(|| format!("no stored resolution for {path}"))
    }

    fn declared_methods(&self, path: &str) -> Result<DeclaredMethods, String> {
        if let Some(file) = self
            .refreshed
            .and_then(|refreshed| refreshed.replaced.get(path))
        {
            return file
                .resolution
                .declared()
                .map_err(|error| error.to_string());
        }
        self.published
            .declared_of(path)
            .ok_or_else(|| format!("no stored method rows for {path}"))
    }

    fn files_with_method(&self, name: &str) -> Result<Vec<String>, String> {
        let mut files = self
            .published
            .files_recording(aft_store::graph::TermKind::MethodName, name.as_bytes());
        let failures = self.published.failures();
        if !failures.is_empty() {
            return Err(failures.join("; "));
        }
        if let Some(refreshed) = self.refreshed {
            files.retain(|file| {
                !refreshed.removed.contains(file) && !refreshed.replaced.contains_key(file)
            });
            files.extend(refreshed.replaced.keys().cloned());
        }
        Ok(files.into_iter().collect())
    }

    fn dead_code_facts(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        if let Some(encoded) = self
            .refreshed
            .and_then(|refreshed| refreshed.records.get(path))
        {
            return ContentRecord::dead_code_facts_of(&encoded.surface, &encoded.body)
                .map(|facts| facts.map(<[u8]>::to_vec))
                .map_err(|error| format!("{path}: changed content record: {error:?}"));
        }
        self.published.dead_code_facts_of(path)
    }
}
