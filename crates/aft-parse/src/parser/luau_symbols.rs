use super::{push_captured_symbol, LangId, Symbol};

pub fn luau_symbol(source: &str, declaration: crate::luau::Declaration<'_>) -> Symbol {
    let mut symbols = Vec::new();
    push_captured_symbol(
        &mut symbols,
        source,
        LangId::Luau,
        declaration.name,
        declaration.definition,
        declaration.kind,
        declaration.parent.into_iter().collect(),
        declaration.exported,
    );
    symbols.remove(0)
}
