//! Symbol-kind priors used by semantic reranking.

use crate::symbols::SymbolKind;

#[derive(Clone, Copy)]
pub(super) enum SemanticKindPriorStrength {
    NaturalLanguage,
    Mixed,
    Inert,
}

pub(super) fn semantic_kind_multiplier(
    kind: &SymbolKind,
    strength: SemanticKindPriorStrength,
) -> f32 {
    match strength {
        SemanticKindPriorStrength::NaturalLanguage => match kind {
            SymbolKind::Function
            | SymbolKind::Task
            | SymbolKind::Kernel
            | SymbolKind::Class
            | SymbolKind::Module
            | SymbolKind::Package
            | SymbolKind::Method
            | SymbolKind::Struct
            | SymbolKind::Interface
            | SymbolKind::Enum
            | SymbolKind::TypeAlias => 1.08,
            SymbolKind::Variable => 0.92,
            SymbolKind::FileSummary => 0.80,
            SymbolKind::Heading | SymbolKind::Macro => 1.0,
        },
        SemanticKindPriorStrength::Mixed => match kind {
            SymbolKind::Function
            | SymbolKind::Task
            | SymbolKind::Kernel
            | SymbolKind::Class
            | SymbolKind::Module
            | SymbolKind::Package
            | SymbolKind::Method
            | SymbolKind::Struct
            | SymbolKind::Interface
            | SymbolKind::Enum
            | SymbolKind::TypeAlias => 1.03,
            SymbolKind::FileSummary => 0.90,
            SymbolKind::Variable | SymbolKind::Heading | SymbolKind::Macro => 1.0,
        },
        SemanticKindPriorStrength::Inert => 1.0,
    }
}
