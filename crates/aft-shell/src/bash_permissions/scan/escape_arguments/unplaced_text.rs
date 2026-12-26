//! The parts of a line that run after a folder change the scan can't follow.
//! A relative path there can't be resolved, so the caller compares it with the
//! end of each protected path instead.

use std::ops::Range;

use super::super::super::{function_scope, heredoc::preorder, tracked_cwd::is_loop};
use super::{
    collect_unplaced_text, decode_escape_argument_word, decode_literal_word, Node, Placements,
};

/// Builtins whose words are themselves code that runs later or after a folder
/// change inside it. The operand of `source` isn't one: it's opened before
/// anything in it runs.
const RUN_THEIR_WORDS: &[&str] = &["eval", "alias", "trap"];

impl Placements<'_> {
    /// Keep the text of those parts, and each word in them that quotes or
    /// escapes spell differently.
    pub(in crate::bash_permissions::scan) fn collect_unplaced_text(
        &self,
        root: Node<'_>,
        source: &str,
    ) {
        let functions = function_scope::definitions(root, source);
        let mut parts: Vec<Range<usize>> = self
            .unfollowed
            .iter()
            .map(|&change| self.after(change, root, source, &functions))
            .collect();
        for node in preorder(root) {
            let repeats = self
                .repeated
                .get(&node.id())
                .is_some_and(|placement| placement.opaque);
            // A function defined before the change can be called after it.
            let called_later = node.kind() == "function_definition" && !self.unfollowed.is_empty();
            if repeats || called_later {
                parts.push(node.byte_range());
            }
        }
        parts.retain(|part| part.start < part.end);
        if parts.is_empty() {
            return;
        }
        parts.sort_unstable_by_key(|part| part.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for part in parts {
            match merged.last_mut().filter(|last| part.start <= last.end) {
                Some(last) => last.end = last.end.max(part.end),
                None => merged.push(part),
            }
        }
        for part in &merged {
            collect_unplaced_text(&source[part.clone()]);
        }
        for node in preorder(root) {
            let range = node.byte_range();
            if !matches!(
                node.kind(),
                "word" | "string" | "raw_string" | "ansi_c_string" | "concatenation"
            ) || !merged
                .iter()
                .any(|part| part.start <= range.start && range.end <= part.end)
            {
                continue;
            }
            let raw = &source[range];
            if let Ok(Some(word)) = decode_escape_argument_word(raw) {
                if word != raw {
                    collect_unplaced_text(&word);
                }
            }
        }
    }

    /// What can run after `change` in the shell that it moves: the rest of
    /// that shell's text, and the whole loop around it, whose next pass runs
    /// the earlier commands again.
    fn after(
        &self,
        change: Node<'_>,
        root: Node<'_>,
        source: &str,
        functions: &[(&str, usize)],
    ) -> Range<usize> {
        let mut cursor = change.walk();
        let runs_words = change.named_children(&mut cursor).any(|word| {
            let raw = &source[word.byte_range()];
            decode_literal_word(raw).is_some_and(|word| {
                RUN_THEIR_WORDS.contains(&word.as_str())
                    || functions.iter().any(|(name, _)| *name == word)
            })
        });
        let mut part = if runs_words {
            change.start_byte()..root.end_byte()
        } else {
            change.end_byte()..root.end_byte()
        };
        let mut node = change;
        loop {
            if is_loop(node) {
                part.start = node.start_byte();
            }
            if self.child_shells.contains(&node.id()) {
                part.end = node.end_byte();
                break;
            }
            let Some(parent) = node.parent() else { break };
            node = parent;
        }
        part
    }
}
