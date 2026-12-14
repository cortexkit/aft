use ast_grep_core::matcher::PatternNode;
use ast_grep_core::source::Edit;

use super::{capture_tokens, find_matches, HdlDocument, MetaVariable, Pattern, Range};

pub struct HdlRewrite<'a> {
    source: &'a str,
    captures: Vec<(Range<usize>, MetaVariable)>,
}

impl<'a> HdlRewrite<'a> {
    pub fn new(source: &'a str, pattern: &Pattern) -> Result<Self, String> {
        let captures: Vec<_> = capture_tokens(source).collect();
        for (span, capture) in &captures {
            if !matches!(
                capture,
                MetaVariable::Capture(_, _) | MetaVariable::MultiCapture(_)
            ) || !defines_capture(&pattern.node, capture)
            {
                return Err(format!("SystemVerilog rewrite references {} without a corresponding named pattern capture.", &source[span.clone()]));
            }
        }
        Ok(Self { source, captures })
    }

    pub fn edits(&self, document: &HdlDocument, pattern: &Pattern) -> Vec<Edit<String>> {
        let mut edits = Vec::new();
        let mut end = 0;
        for matched in find_matches(&document.root(), pattern) {
            let range = matched.range();
            // Replace the outer match only when more than one match contains
            // the same bytes, just as on the linked-language replace path.
            if range.start < end {
                continue;
            }
            end = range.end;
            let mut inserted_text = Vec::new();
            let mut offset = 0;
            for (span, capture) in &self.captures {
                inserted_text.extend_from_slice(&self.source.as_bytes()[offset..span.start]);
                if let Some(bytes) = matched.get_env().get_var_bytes(capture) {
                    inserted_text.extend_from_slice(bytes);
                }
                offset = span.end;
            }
            inserted_text.extend_from_slice(&self.source.as_bytes()[offset..]);
            edits.push(Edit {
                position: range.start,
                deleted_length: range.len(),
                inserted_text,
            });
        }
        edits
    }
}

fn defines_capture(node: &PatternNode, reference: &MetaVariable) -> bool {
    match (node, reference) {
        (
            PatternNode::MetaVar {
                meta_var: MetaVariable::Capture(name, _),
            },
            MetaVariable::Capture(expected, _),
        )
        | (
            PatternNode::MetaVar {
                meta_var: MetaVariable::MultiCapture(name),
            },
            MetaVariable::MultiCapture(expected),
        ) => name == expected,
        (PatternNode::Internal { children, .. }, reference) => children
            .iter()
            .any(|child| defines_capture(child, reference)),
        _ => false,
    }
}
