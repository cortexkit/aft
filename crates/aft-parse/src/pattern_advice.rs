//! Advice for an ast-grep pattern that can't match what its author meant.

use crate::ast_grep_lang::AstGrepLang;

/// The advice for `pattern` in `lang`, or `None` when nothing looks wrong.
pub fn advice(_pattern: &str, _lang: &AstGrepLang) -> Option<String> {
    None
}
