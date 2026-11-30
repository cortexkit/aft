use std::ops::ControlFlow;
use std::path::Path;
use std::time::Instant;

use aft_base::work_deadline;
use tree_sitter::{ParseOptions, Parser, Tree};

use super::{AftError, LangId};

/// One parsing boundary for fresh and reused parsers, including native grammars.
pub fn parse_with_parser(
    parser: &mut Parser,
    path: &Path,
    source: &str,
    lang: LangId,
    old_tree: Option<&Tree>,
) -> Result<Tree, AftError> {
    if crate::grammar::extractor_name(lang).is_some()
        && source.len() > super::downloaded::MAX_SOURCE_BYTES
    {
        return Err(AftError::SourceTooLarge {
            path: path.display().to_string(),
            limit_bytes: super::downloaded::MAX_SOURCE_BYTES as u64,
        });
    }
    let no_tree = || AftError::ParseError {
        message: format!("tree-sitter parse returned None for {}", path.display()),
    };
    let grammar_limit = crate::grammar::extractor_name(lang).map(|language| {
        let limit = crate::grammar::parse_deadline(language).expect("extractor has a deadline");
        (language, limit, Instant::now() + limit)
    });
    let Some(deadline) = work_deadline::current()
        .into_iter()
        .chain(grammar_limit.map(|(_, _, deadline)| deadline))
        .min()
    else {
        return parser.parse(source, old_tree).ok_or_else(no_tree);
    };
    let result = parse_with_checkpoints(parser, source, old_tree, || Instant::now() >= deadline);
    check_work_deadline()?;
    if result.is_none() && Instant::now() >= deadline {
        if let Some((language, limit, _)) = grammar_limit {
            return Err(AftError::GrammarParseTimeout {
                path: path.display().to_string(),
                language: language.into(),
                timeout_ms: limit.as_millis().min(u64::MAX as u128) as u64,
            });
        }
    }
    result.ok_or_else(no_tree)
}

pub(super) fn check_work_deadline() -> Result<(), AftError> {
    if work_deadline::expired() {
        return Err(AftError::ParseError {
            message: "Syntax processing deadline elapsed".into(),
        });
    }
    Ok(())
}

pub(super) fn parse_with_checkpoints(
    parser: &mut Parser,
    source: &str,
    old_tree: Option<&Tree>,
    mut expired: impl FnMut() -> bool,
) -> Option<Tree> {
    if expired() {
        return None;
    }
    let mut cancelled = false;
    // Tree-sitter checks between operations, not inside a single lexer or
    // external scanner call (native or Wasm).
    let mut progress = |_: &tree_sitter::ParseState| {
        if expired() {
            cancelled = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let bytes = source.as_bytes();
    let tree = parser.parse_with_options(
        &mut |offset, _| bytes.get(offset..).unwrap_or_default(),
        old_tree,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    );
    let past_deadline = expired();
    if cancelled || past_deadline {
        // A cancelled parse is resumable by default. Do not resume it with
        // the unrelated input of the next user of a reused parser.
        parser.reset();
        return None;
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_deadline_stops_in_progress_and_resets_the_native_parser() {
        let mut parser = Parser::new();
        super::super::initialize_parser(&mut parser, LangId::Rust).unwrap();
        let mut checks = 0;
        let source = "fn old_input() {}\n".repeat(256);
        let tree = parse_with_checkpoints(&mut parser, &source, None, || {
            checks += 1;
            checks == 2
        });
        assert!(tree.is_none());
        assert_eq!(checks, 3, "the second check must be inside the parse");
        let tree = parser.parse("struct Next;", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(),
            "(source_file (struct_item name: (type_identifier)))"
        );
    }
}
