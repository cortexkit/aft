//! What one module path means in one source file of one checkout.

use std::collections::BTreeSet;
use std::path::Path;

use super::facts::FactPaths;
use super::{module_dependencies_with_memo, module_ref_target};
use crate::callgraph;
use crate::parser::LangId;

/// The file a module path names, kept apart from the files that can change
/// that answer. Which of several same-stem files wins (`user.service.ts` or
/// `user.service.js`) is the resolver's decision. It can't be read back from
/// `candidates`, which is ordered by name, not by precedence.
///
/// Both fields depend on which files the checkout has, so a binding is never
/// part of a record that is keyed by a file's content alone.
pub(super) struct ModuleBinding {
    /// The file the JavaScript and TypeScript resolver chose. Always `None`
    /// for a file of another language, whose own precedence is applied where
    /// its file index is built.
    pub(super) target: Option<String>,
    /// Every file that could be the target, missing ones included, so that
    /// adding or removing one of them binds the importer again.
    pub(super) candidates: BTreeSet<String>,
}

impl ModuleBinding {
    pub(super) fn resolve(
        project_root: &Path,
        caller_file: &str,
        lang: LangId,
        module_path: &str,
        facts: &FactPaths<'_>,
    ) -> Self {
        // Shared by both answers, so the resolver runs once per module path.
        let memo = callgraph::ModuleResolutionMemo::default();
        let candidates = module_dependencies_with_memo(
            project_root,
            &project_root.join(caller_file),
            module_path,
            &memo,
            facts,
        );
        let target = if resolver_selects_target(lang) {
            module_ref_target(
                project_root,
                caller_file,
                "import",
                module_path,
                &memo,
                facts,
                |file| facts.is_file(&project_root.join(file)),
            )
        } else {
            None
        };
        Self { target, candidates }
    }
}

/// Whether imports and re-exports of `lang` take their target from
/// [`ModuleBinding::target`].
pub(super) fn resolver_selects_target(lang: LangId) -> bool {
    matches!(lang, LangId::TypeScript | LangId::Tsx | LangId::JavaScript)
}
