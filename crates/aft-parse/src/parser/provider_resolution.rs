use std::collections::HashSet;
use std::path::Path;

use super::{AftError, FileParser, SymbolMatch, TreeSitterProvider};
use crate::language::LanguageProvider;

/// Let symbol edits use a cached grammar without requesting a download.
/// Other providers own their symbol resolution policy.
pub fn resolve_symbol_with_stored_grammar(
    provider: &dyn LanguageProvider,
    file: &Path,
    name: &str,
) -> Result<Vec<SymbolMatch>, AftError> {
    if let Some(provider) = provider.as_any().downcast_ref::<TreeSitterProvider>() {
        resolve(provider, file, name, true)
    } else {
        provider.resolve_symbol(file, name)
    }
}

pub(super) fn resolve(
    provider: &TreeSitterProvider,
    file: &Path,
    name: &str,
    dynamic_languages: bool,
) -> Result<Vec<SymbolMatch>, AftError> {
    let mut parser = FileParser::with_symbol_cache(provider.symbol_cache())
        .with_dynamic_languages(dynamic_languages);
    let matches = provider.resolve_symbol_inner(&mut parser, file, name, 0, &mut HashSet::new())?;
    if matches.is_empty() {
        Err(AftError::SymbolNotFound {
            name: name.to_string(),
            file: file.display().to_string(),
        })
    } else {
        Ok(matches)
    }
}
