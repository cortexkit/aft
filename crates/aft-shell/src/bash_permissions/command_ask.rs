//! The question about one shell command.

use std::collections::HashSet;

use super::{arity, scan::push_ask, PermissionAsk, PermissionKind};

/// What an "always" answer saves for a command with these words.
pub(super) fn stable_always(tokens: &[String]) -> Vec<String> {
    let stable = arity::prefix(tokens).join(" ");
    if stable.is_empty() {
        return Vec::new();
    }
    vec![format!("{stable} *")]
}

pub(super) fn push_bash_ask(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    patterns: Vec<String>,
    always: Vec<String>,
) {
    if always.is_empty() {
        return;
    }
    push_ask(
        asks,
        seen,
        PermissionAsk {
            kind: PermissionKind::Bash,
            patterns,
            always,
            reason: None,
            unreadable: false,
            directories: None,
            copy_budget_only: false,
            targets: Vec::new(),
        },
    );
}
