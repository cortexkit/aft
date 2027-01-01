use std::{io, path::Path};

use crate::bounded_io;
use crate::large_read_counts::{allow_whole, record_whole, Site};

impl super::FileParser {
    /// Extract symbols for a preview from bytes the caller already checked.
    /// Unlike `extract_symbols`, this never publishes to a symbol index.
    #[doc(hidden)]
    pub fn symbols_from_preview_source(
        path: &Path,
        source: &str,
        lang: super::LangId,
    ) -> Result<Vec<crate::symbols::Symbol>, crate::error::AftError> {
        let (tree, lang) = super::parse_resolved_source(path, source, lang)?;
        #[cfg(any(test, feature = "test-support"))]
        super::work_counters::TREE_PARSES.with(|count| count.set(count.get() + 1));
        super::parse_deadline::check_work_deadline()?;
        super::navigation_symbols::extract(source, &tree, lang)
    }

    /// Parse the same checked source and metadata used for a file-table row.
    /// The cache stamp describes the opened handle, not a later path lookup.
    #[doc(hidden)]
    pub fn parse_read_snapshot(
        path: &Path,
        source: String,
        metadata: &std::fs::Metadata,
        lang: super::LangId,
    ) -> Result<super::ParsedFile, crate::error::AftError> {
        use super::{
            content_hash_for_source, parse_resolved_source, rust_modules, ParsedFile, Stamp,
        };
        use std::{sync::Arc, time::SystemTime};

        let (tree, lang) = parse_resolved_source(path, &source, lang)?;
        #[cfg(any(test, feature = "test-support"))]
        super::work_counters::TREE_PARSES.with(|count| count.set(count.get() + 1));
        let modules = (lang == super::LangId::Rust)
            .then(|| Arc::new(rust_modules(tree.root_node(), &source)));
        let size = source.len() as u64;
        Ok(ParsedFile {
            content_hash: content_hash_for_source(&source),
            source: Arc::new(source),
            tree,
            lang,
            modules,
            mtime: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            stamp: (size == metadata.len())
                .then(|| Stamp::of(metadata))
                .flatten(),
            size,
        })
    }
}

pub(super) fn read_local_source(path: &Path) -> io::Result<String> {
    aft_base::cloud_files::require_local(path)?;
    read_source(path)
}

pub fn read_source(path: &Path) -> io::Result<String> {
    #[cfg(any(test, feature = "test-support"))]
    super::work_counters::SOURCE_READS.with(|count| count.set(count.get() + 1));
    if super::downloaded::is_hdl_path(path) {
        return super::downloaded::read_source(path);
    }
    if !bounded_io::skip_disclosure_active() {
        return bounded_io::read_to_string(path);
    }
    let mut reader = bounded_io::reader(path, None)?;
    allow_whole(Site::ParseSource, path, reader.size_at_open())?;
    let bytes = reader.append(Vec::new(), reader.size_at_open() as usize)?;
    let source = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    record_whole(Site::ParseSource, source.len());
    Ok(source)
}

#[cfg(test)]
mod tests {
    #[test]
    fn cloud_header_language_detection_does_not_read_source() {
        use super::super::{detect_language, work_counters, LangId};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote.h");
        std::fs::write(&path, "namespace cpp { int x; }\n").unwrap();
        let _cloud = aft_base::cloud_files::test_support::mark_cloud_only(&path);
        let before = work_counters::SOURCE_READS.with(|count| count.get());
        assert_eq!(detect_language(&path), Some(LangId::C));
        assert_eq!(
            work_counters::SOURCE_READS.with(|count| count.get()),
            before
        );
    }
}
