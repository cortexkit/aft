use crate::symbols::SymbolKind;

pub(super) fn embedding_kind_label(kind: &SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Function => "function",
        SymbolKind::Kernel => "kernel",
        SymbolKind::Class => "class",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Interface => "interface",
        SymbolKind::Enum => "enum",
        SymbolKind::TypeAlias => "type",
        SymbolKind::Variable => "variable",
        SymbolKind::Heading => "heading",
        SymbolKind::FileSummary => "file-summary",
        SymbolKind::Macro => "macro",
        SymbolKind::Module => "module",
        SymbolKind::Package => "package",
        SymbolKind::Task => "task",
    }
}

// Serialization helpers
pub(super) fn symbol_kind_to_u8(kind: &SymbolKind) -> u8 {
    match kind {
        SymbolKind::Function | SymbolKind::Task => 0,
        SymbolKind::Class | SymbolKind::Module | SymbolKind::Package => 1,
        SymbolKind::Method => 2,
        SymbolKind::Struct => 3,
        SymbolKind::Interface => 4,
        SymbolKind::Enum => 5,
        SymbolKind::TypeAlias => 6,
        SymbolKind::Variable => 7,
        SymbolKind::Heading => 8,
        SymbolKind::FileSummary => 9,
        SymbolKind::Kernel => 10,
        SymbolKind::Macro => {
            unreachable!("navigation-only macro cannot be serialized as a search chunk")
        }
    }
}

pub(super) fn u8_to_symbol_kind(v: u8) -> Result<SymbolKind, String> {
    Ok(match v {
        0 => SymbolKind::Function,
        1 => SymbolKind::Class,
        2 => SymbolKind::Method,
        3 => SymbolKind::Struct,
        4 => SymbolKind::Interface,
        5 => SymbolKind::Enum,
        6 => SymbolKind::TypeAlias,
        7 => SymbolKind::Variable,
        8 => SymbolKind::Heading,
        9 => SymbolKind::FileSummary,
        10 => SymbolKind::Kernel,
        _ => return Err(format!("invalid semantic symbol kind: {v}")),
    })
}
