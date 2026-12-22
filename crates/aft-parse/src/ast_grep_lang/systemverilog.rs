//! AST-grep documents backed by the verified, downloadable HDL grammar.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use ast_grep_core::matcher::{MatcherExt, PatternBuilder};
use ast_grep_core::meta_var::MetaVariable;
use ast_grep_core::tree_sitter::{LanguageExt, StrDoc, TSLanguage};
use ast_grep_core::{AstGrep, Language, Matcher, Node, NodeMatch, Pattern, PatternError};

use crate::error::AftError;
use crate::parser::{self, downloaded, LangId};

mod rewrite;
pub use rewrite::HdlRewrite;

pub type HdlDocument = AstGrep<StrDoc<SystemVerilogLang>>;

pub fn find_matches<'a, 'r: 'a>(
    root: &'a Node<'r, StrDoc<SystemVerilogLang>>,
    pattern: &'a Pattern,
) -> impl Iterator<Item = NodeMatch<'r, StrDoc<SystemVerilogLang>>> + 'a {
    let kinds = pattern.potential_kinds();
    root.dfs()
        .map_while(move |node| {
            if aft_base::work_deadline::expired() {
                return None;
            }
            Some(
                if kinds
                    .as_ref()
                    .is_none_or(|kinds| kinds.contains(node.kind_id().into()))
                {
                    pattern.match_node(node)
                } else {
                    None
                },
            )
        })
        .flatten()
}

#[derive(Clone)]
pub struct SystemVerilogLang {
    grammar: TSLanguage,
    captures: Arc<HashMap<String, MetaVariable>>,
}

impl Language for SystemVerilogLang {
    fn kind_to_id(&self, kind: &str) -> u16 {
        self.grammar.id_for_node_kind(kind, true)
    }

    fn field_to_id(&self, field: &str) -> Option<u16> {
        self.grammar.field_id_for_name(field).map(|id| id.get())
    }

    fn build_pattern(&self, builder: &PatternBuilder) -> Result<Pattern, PatternError> {
        builder.build(|source| {
            let tree = parse_pattern_tree(source).map_err(|error| error.to_string())?;
            Ok(self.document(source, tree))
        })
    }

    fn extract_meta_var(&self, source: &str) -> Option<MetaVariable> {
        self.captures.get(source).cloned()
    }
}

impl LanguageExt for SystemVerilogLang {
    fn get_ts_language(&self) -> TSLanguage {
        self.grammar.clone()
    }
}

fn parse_pattern_tree(source: &str) -> Result<tree_sitter::Tree, AftError> {
    parser::parse_source_with_cached_parser(
        Path::new("<SystemVerilog pattern>.sv"),
        source,
        LangId::SystemVerilog,
    )
}

fn parse_document_tree(path: &Path, source: &str) -> Result<Option<tree_sitter::Tree>, AftError> {
    // Coq also uses .v. In an explicit HDL search, headers can contain only
    // declarations or directives, so they don't need a design unit.
    if path.extension().is_some_and(|ext| ext == "v") {
        return downloaded::classify_hdl_source(path, source);
    }
    downloaded::parse_known_hdl(path, source).map(Some)
}

impl SystemVerilogLang {
    pub fn new(grammar: TSLanguage) -> Self {
        Self {
            grammar,
            captures: Arc::default(),
        }
    }

    fn document(&self, source: &str, tree: tree_sitter::Tree) -> StrDoc<Self> {
        StrDoc {
            src: source.to_owned(),
            lang: self.clone(),
            tree,
        }
    }

    pub fn parse_document(
        &self,
        path: &Path,
        source: &str,
    ) -> Result<Option<HdlDocument>, AftError> {
        let Some(tree) = parse_document_tree(path, source)? else {
            return Ok(None);
        };
        if tree.root_node().has_error() {
            return Err(AftError::ParseError {
                message: format!("SystemVerilog source has syntax errors: {}", path.display()),
            });
        }
        Ok(Some(AstGrep::doc(self.document(source, tree))))
    }

    pub fn check_rewrite_syntax(path: &Path, source: &str) -> Result<Option<bool>, AftError> {
        parse_document_tree(path, source).map(|tree| tree.map(|tree| !tree.root_node().has_error()))
    }

    /// Compile one design unit, module member, or procedural statement.
    /// No match may include bytes from the synthetic context.
    pub fn compile_pattern(&self, pattern: &str) -> Result<Option<Pattern>, AftError> {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return Ok(None);
        }
        downloaded::check_source_size(
            Path::new("<SystemVerilog pattern>.sv"),
            pattern.len() as u64,
        )?;
        let (body, captures) = encode_pattern(pattern);
        let pattern_lang = Self {
            grammar: self.grammar.clone(),
            captures: Arc::new(captures),
        };
        for (prefix, suffix) in [
            ("module aft_pattern;\n", "\nendmodule"),
            ("module aft_pattern; initial begin\n", "\nend endmodule"),
            ("", ""),
        ] {
            let source = format!("{prefix}{body}{suffix}");
            let tree = parse_pattern_tree(&source)?;
            if tree.root_node().has_error() {
                continue;
            }
            let doc = AstGrep::doc(pattern_lang.document(&source, tree));
            // Pass the root's children so a bare compilation unit is never
            // selected in place of its only real item.
            let span = prefix.len()..prefix.len() + body.len();
            let node = doc
                .root()
                .children()
                .find_map(|node| exact_node(node, &span));
            if let Some(node) = node {
                let compiled = Pattern::from(node);
                if !matches!(
                    compiled.node,
                    ast_grep_core::matcher::PatternNode::MetaVar { .. }
                ) {
                    return Ok(Some(compiled));
                }
            }
        }
        Ok(None)
    }
}

fn exact_node<'a>(
    node: Node<'a, StrDoc<SystemVerilogLang>>,
    span: &Range<usize>,
) -> Option<Node<'a, StrDoc<SystemVerilogLang>>> {
    let node_span = node.range();
    if node.is_named() && node.kind() != "comment" && &node_span == span {
        return Some(node);
    }
    if node_span.start <= span.start && node_span.end >= span.end {
        return node.children().find_map(|child| exact_node(child, span));
    }
    None
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

/// Visit whole dollar tokens outside literals, comments and escaped names.
/// An all-uppercase name is an AST-grep capture; lowercase HDL system tasks
/// are not. A `$` inside a simple identifier belongs to that identifier.
pub fn capture_tokens(source: &str) -> impl Iterator<Item = (Range<usize>, MetaVariable)> + '_ {
    let bytes = source.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while let Some(&byte) = bytes.get(i) {
            let start = i;
            i += 1;
            match byte {
                b'"' => {
                    while let Some(&byte) = bytes.get(i) {
                        i += 1;
                        if byte == b'"' {
                            break;
                        }
                        if byte == b'\\' && i < bytes.len() {
                            i += 1;
                        }
                    }
                }
                b'\\' => {
                    while bytes.get(i).is_some_and(|byte| !byte.is_ascii_whitespace()) {
                        i += 1;
                    }
                }
                b'/' if bytes.get(i) == Some(&b'/') => {
                    while bytes.get(i).is_some_and(|&byte| byte != b'\n') {
                        i += 1;
                    }
                }
                b'/' if bytes.get(i) == Some(&b'*') => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes.get(i..i + 2) == Some(b"*/") {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'$' => {
                    while bytes.get(i) == Some(&b'$') {
                        i += 1;
                    }
                    let run = i - start;
                    let name_start = i;
                    while bytes.get(i).is_some_and(|&byte| is_identifier_byte(byte)) {
                        i += 1;
                    }
                    let name = &source[name_start..i];
                    let valid_name = name
                        .as_bytes()
                        .first()
                        .is_some_and(|byte| byte.is_ascii_uppercase() || *byte == b'_')
                        && name.bytes().all(|byte| {
                            byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                        });
                    let mv = match (run, valid_name) {
                        (3, _) if name.is_empty() || (valid_name && name.starts_with('_')) => {
                            MetaVariable::Multiple
                        }
                        (3, true) => MetaVariable::MultiCapture(name.to_owned()),
                        (1 | 2, true) if name.starts_with('_') => MetaVariable::Dropped(run == 1),
                        (1 | 2, true) => MetaVariable::Capture(name.to_owned(), run == 1),
                        _ => continue,
                    };
                    return Some((start..i, mv));
                }
                byte if is_identifier_byte(byte) || byte == b'`' => {
                    while bytes.get(i).is_some_and(|&byte| is_identifier_byte(byte)) {
                        i += 1;
                    }
                }
                _ => {}
            }
        }
        None
    })
}

fn encode_pattern(source: &str) -> (String, HashMap<String, MetaVariable>) {
    const BASE: &str = "__aft_capture_";
    let occupied: HashSet<usize> = source
        .match_indices(BASE)
        .filter_map(|(offset, _)| {
            let suffix = &source[offset + BASE.len()..];
            let digits = suffix.bytes().position(|byte| !byte.is_ascii_digit())?;
            if suffix.as_bytes()[digits] == b'_' {
                suffix[..digits].parse().ok()
            } else {
                None
            }
        })
        .collect();
    let namespace = (0..)
        .find(|index| !occupied.contains(index))
        .expect("finite source");
    let mut output = String::new();
    let mut captures = HashMap::new();
    let mut offset = 0;
    for (span, mv) in capture_tokens(source) {
        output.push_str(&source[offset..span.start]);
        let sentinel = format!("{BASE}{namespace}_{}", captures.len());
        output.push_str(&sentinel);
        captures.insert(sentinel, mv);
        offset = span.end;
    }
    output.push_str(&source[offset..]);
    (output, captures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemverilog_ast_capture_tokens_keep_literal_dollars_and_avoid_sentinel_collisions() {
        let source = r#"$display("$LITERAL", $ARG, foo$BAR, \$ESCAPED /* $COMMENT */); __aft_capture_0_0 = $VAL; // $$$"#;
        let (encoded, captures) = encode_pattern(source);
        assert_eq!(
            encoded,
            r#"$display("$LITERAL", __aft_capture_1_0, foo$BAR, \$ESCAPED /* $COMMENT */); __aft_capture_0_0 = __aft_capture_1_1; // $$$"#
        );
        assert_eq!(captures.len(), 2);
        assert_eq!(
            captures["__aft_capture_1_0"],
            MetaVariable::Capture("ARG".into(), true)
        );
        assert_eq!(
            captures["__aft_capture_1_1"],
            MetaVariable::Capture("VAL".into(), true)
        );
        assert!(!captures.contains_key("__aft_capture_0_0"));
    }
}
