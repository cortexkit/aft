//! Writes through a descriptor alias. On Linux, and in Cygwin and MSYS2
//! which emulate it, `/dev/stdin`, `/dev/stdout`, `/dev/stderr` and
//! `/dev/fd/N` lead to `/proc/self/fd/N`, and opening one opens the file
//! that descriptor refers to again, with the new mode. So
//! `echo x < f > /dev/stdin` truncates and writes `f`, and so does
//! `exec 3<f; cp g /dev/fd/3`. Which descriptor ends up behind which alias
//! can't be followed through every duplication and nested shell, so a line
//! that names an alias anywhere (a redirect target, a writer's operand such
//! as `cp`, `tee` or `dd of=`, or the code it runs) counts every input
//! redirect it opens as a write. Without an alias the descriptors are the
//! tool's own pipes, and the scan keeps the device allowlist for them.

use std::cell::Cell;

use tree_sitter::Node;

const ALIASES: &[&str] = &["/dev/stdin", "/dev/stdout", "/dev/stderr", "/dev/fd/"];

thread_local! {
    /// Whether the line being scanned, or a line that runs it, names an
    /// alias.
    static REOPENS: Cell<bool> = const { Cell::new(false) };
}

/// Restores the enclosing scan's state when a scan of one line ends.
pub(super) struct Scope(bool);

impl Drop for Scope {
    fn drop(&mut self) {
        REOPENS.with(|reopens| reopens.set(self.0));
    }
}

/// Notes whether the line `source` (parsed as `root`) names an alias, for
/// as long as the returned scope lives. Code the line runs keeps the answer
/// of the line around it: `bash -c 'cat < f' > /dev/stdin` writes `f`.
pub(super) fn enter(root: Node<'_>, source: &str) -> Scope {
    let enclosing = reopens();
    let names = enclosing || names_alias(root, source);
    REOPENS.with(|reopens| reopens.set(names));
    Scope(enclosing)
}

/// Whether an input redirect in the line may be written through an alias.
pub(super) fn reopens() -> bool {
    REOPENS.with(Cell::get)
}

/// The text as written, and each word after quote removal, so
/// `/dev/'std'in` counts as well.
fn names_alias(root: Node<'_>, source: &str) -> bool {
    if mentions(source) {
        return true;
    }
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if matches!(
            node.kind(),
            "word" | "string" | "raw_string" | "ansi_c_string" | "concatenation"
        ) {
            let text = &source[node.byte_range()];
            let decoded = crate::bash_parse::decode_literal_word(text)
                .unwrap_or_else(|| super::scan::unquote(text));
            if mentions(&decoded) {
                return true;
            }
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return false;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

fn mentions(text: &str) -> bool {
    ALIASES.iter().any(|alias| text.contains(alias))
}
