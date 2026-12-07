use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use super::{
    complete_rust_trait_members, content_hash_for_source, extract_tree_symbols_with,
    parse_deadline, rust_modules, AftError, Direct, FileParser, LangId, ParsedFile, Stamp, Symbol,
    Tree,
};

pub(super) fn extract(source: &str, tree: &Tree, lang: LangId) -> Result<Vec<Symbol>, AftError> {
    let mut symbols = extract_tree_symbols_with(source, tree, lang, Direct, true)?;
    if lang == LangId::Rust {
        complete_rust_trait_members(
            &mut symbols,
            crate::callgraph::rust_trait_members(source, tree.root_node(), Direct),
        );
    }
    Ok(symbols)
}

impl FileParser {
    /// Count navigation symbols from a scanner's bounded source read, retaining
    /// the resulting outline table for later requests without reopening the file.
    pub fn count_symbols_with_reader(
        &mut self,
        path: &Path,
        read: impl FnOnce(&Path) -> io::Result<String>,
    ) -> Result<usize, AftError> {
        let file_error = |error| AftError::FileNotFound {
            path: format!("{}: {error}", path.display()),
        };
        let metadata = crate::bounded_io::metadata(path).map_err(file_error)?;
        let mtime = metadata.modified().unwrap_or(UNIX_EPOCH);
        let stamp = Stamp::of(&metadata);
        let source = read(path).map_err(file_error)?;
        let stamp = stamp.and_then(|stamp| stamp.unchanged_after(path));
        let size = source.len() as u64;
        let content_hash = content_hash_for_source(&source);
        let (tree, lang) = self.parse_with_source(path, &source, mtime, size, content_hash)?;
        parse_deadline::check_work_deadline()?;
        let parsed = ParsedFile {
            modules: (lang == LangId::Rust)
                .then(|| Arc::new(rust_modules(tree.root_node(), &source))),
            source: Arc::new(source),
            tree: tree.clone(),
            lang,
            mtime,
            stamp,
            size,
            content_hash,
        };
        self.extract_symbols_from_snapshot(path, &parsed)
            .map(|symbols| symbols.len())
    }
}
