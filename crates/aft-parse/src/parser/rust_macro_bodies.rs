use std::path::Path;

use super::{grammar_for, parse_with_parser, LangId, Node, Parser, RefCell, Tree};

thread_local! {
    // Macro bodies are parsed with included ranges; keeping that parser apart
    // from the shared per-language parsers means a leftover range restriction
    // can never leak into an ordinary whole-file parse.
    static RUST_MACRO_BODY_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

/// The byte span strictly inside a token tree's delimiters, or `None` when the
/// tree holds nothing but whitespace.
pub(super) fn rust_token_tree_interior(
    source: &str,
    token_tree: &Node,
) -> Option<tree_sitter::Range> {
    let open = token_tree.child(0)?;
    let last = u32::try_from(token_tree.child_count().checked_sub(1)?).ok()?;
    let close = token_tree.child(last)?;
    if open.id() == close.id() || !matches!(open.kind(), "{" | "(" | "[") {
        return None;
    }
    let start_byte = open.end_byte();
    let end_byte = close.start_byte();
    if source.get(start_byte..end_byte)?.trim().is_empty() {
        return None;
    }
    Some(tree_sitter::Range {
        start_byte,
        end_byte,
        start_point: open.end_position(),
        end_point: close.start_position(),
    })
}

/// Parse one macro body as Rust items. The parse is restricted to the body's
/// byte range of the original source, so it costs only the body's size and
/// every node position already refers to the original file; line ranges and
/// symbol text need no remapping. A body that does not parse cleanly (for
/// example a template using `$(...)*` repetitions) yields `None` and
/// contributes nothing.
pub(super) fn parse_rust_macro_body(source: &str, body: tree_sitter::Range) -> Option<Tree> {
    RUST_MACRO_BODY_PARSER.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            let mut parser = Parser::new();
            parser.set_language(&grammar_for(LangId::Rust).ok()?).ok()?;
            *slot = Some(parser);
        }
        let parser = slot.as_mut()?;
        parser.set_included_ranges(&[body]).ok()?;
        #[cfg(any(test, feature = "test-support"))]
        parser.note_parse();
        let tree = parse_with_parser(parser, Path::new(""), source, LangId::Rust, None).ok()?;
        if tree.root_node().has_error() {
            return None;
        }
        Some(tree)
    })
}
