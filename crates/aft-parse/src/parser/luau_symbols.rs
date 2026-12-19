use super::{captured_symbol, LangId, Symbol};

pub fn luau_symbol(source: &str, declaration: crate::luau::Declaration<'_>) -> Symbol {
    captured_symbol(
        source,
        LangId::Luau,
        declaration.name,
        declaration.definition,
        declaration.kind,
        declaration.parent.into_iter().collect(),
        declaration.exported,
    )
}
