use super::{
    complete_rust_trait_members, extract_tree_symbols_with, AftError, Direct, LangId, Symbol, Tree,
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
