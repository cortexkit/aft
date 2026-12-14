//! Writes through a descriptor alias. Linux exposes open descriptors as
//! `/proc/self/fd/N`, `/proc/thread-self/fd/N` and `/proc/PID/fd/N`; `/dev/fd/N`
//! and the standard-stream names can also open the file again, with the new
//! mode. Cygwin and MSYS2 emulate descriptor aliases. So
//! `echo x < f > /dev/stdin` truncates and writes `f`, and so does
//! `exec 3<f; cp g /dev/fd/3`. A line that names the alias of descriptor N
//! anywhere (a redirect target, a writer's operand such as `cp`, `tee` or
//! `dd of=`, or the code it runs) counts an input redirect on N as a
//! write. Which descriptor ends up behind which alias can't be followed
//! through duplications (`3<&0`, `2>&1`), `exec`, descriptors named by a
//! variable (`{fd}<f`, `/dev/fd/$fd`) or code the line runs, so with any
//! of those every input redirect counts. A line that names no alias keeps
//! its input redirects as reads, and the scan keeps the device allowlist
//! for the aliases themselves.

use std::cell::Cell;

use tree_sitter::Node;

/// Which input redirects of a line may be written through an alias.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reopens {
    Nothing,
    /// Those on the descriptors whose bits are set (0 to 127).
    Descriptors(u128),
    All,
}

thread_local! {
    /// Which input redirects the line being scanned may write. Code a line
    /// runs gets `All` when the line around it names any alias.
    static REOPENS: Cell<Reopens> = const { Cell::new(Reopens::Nothing) };
}

/// Restores the enclosing scan's state when a scan of one line ends.
pub(super) struct Scope(Reopens);

impl Drop for Scope {
    fn drop(&mut self) {
        REOPENS.with(|reopens| reopens.set(self.0));
    }
}

/// Notes which input redirects the line `source` (parsed as `root`) may
/// write through an alias, for as long as the returned scope lives.
/// `runs_code` is whether the line runs code of its own (`bash -c`,
/// `xargs`, `source`). Code the line runs counts every input redirect when
/// the line around it names an alias, or when the line's text, with its
/// quotes and backslashes removed, holds `/dev/` or `/proc/` anywhere,
/// since that code may move descriptors the scan can't follow.
pub(super) fn enter(root: Node<'_>, source: &str, runs_code: bool) -> Scope {
    let enclosing = REOPENS.with(Cell::get);
    let here = if enclosing == Reopens::Nothing {
        line_aliases(root, source, runs_code)
    } else {
        Reopens::All
    };
    REOPENS.with(|reopens| reopens.set(here));
    Scope(enclosing)
}

/// Whether an input redirect on `descriptor` (`None` when the scan can't
/// tell which) may be written through an alias.
pub(super) fn reopens(descriptor: Option<u32>) -> bool {
    match REOPENS.with(Cell::get) {
        Reopens::Nothing => false,
        Reopens::All => true,
        Reopens::Descriptors(bits) => descriptor
            .is_none_or(|descriptor| descriptor < 128 && bits & (1u128 << descriptor) != 0),
    }
}

/// The aliases the line names, in the text as written and in each word
/// after quote removal (so `/dev/'std'in` and `/proc/'self'/fd/N` count as well).
fn line_aliases(root: Node<'_>, source: &str, runs_code: bool) -> Reopens {
    if runs_code && names_device_folder(source) {
        return Reopens::All;
    }
    let mut found = Found::default();
    found.text(source);
    let mut moves = false;
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let text = &source[node.byte_range()];
        match node.kind() {
            "word" | "string" | "raw_string" | "ansi_c_string" | "concatenation" => {
                let decoded = crate::bash_parse::decode_literal_word(text)
                    .unwrap_or_else(|| super::scan::unquote(text));
                found.text(&decoded);
                moves |= decoded == "exec";
            }
            ">&" | "<&" => moves = true,
            _ => {}
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                if !found.named {
                    return Reopens::Nothing;
                }
                return if found.any || moves || runs_code || names_descriptor_variable(source) {
                    Reopens::All
                } else {
                    Reopens::Descriptors(found.bits)
                };
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// The aliases a line names: the descriptors they reopen, and whether one
/// names a descriptor the scan can't tell.
#[derive(Default)]
struct Found {
    named: bool,
    bits: u128,
    /// An alias whose descriptor the scan can't tell, such as `/dev/fd/$fd`.
    any: bool,
}

impl Found {
    fn text(&mut self, text: &str) {
        for (at, _) in text.match_indices("/dev/") {
            let rest = skip_separators(&text[at + "/dev/".len()..]);
            if rest.starts_with("stdin") {
                self.descriptor(Some(0));
            } else if rest.starts_with("stdout") {
                self.descriptor(Some(1));
            } else if rest.starts_with("stderr") {
                self.descriptor(Some(2));
            } else if let Some(number) = rest.strip_prefix("fd/") {
                self.descriptor(descriptor_number(skip_separators(number)));
            }
        }
        for (at, _) in text.match_indices("/proc/") {
            let rest = skip_separators(&text[at + "/proc/".len()..]);
            let Some((process, rest)) = rest.split_once('/') else {
                continue;
            };
            let rest = skip_separators(rest);
            let known_process = matches!(process, "self" | "thread-self")
                || (!process.is_empty() && process.bytes().all(|byte| byte.is_ascii_digit()));
            if let Some(number) = rest.strip_prefix("fd/").filter(|_| known_process) {
                self.descriptor(descriptor_number(skip_separators(number)));
            } else if !process.contains(alias_word_end)
                && rest
                    .split(alias_word_end)
                    .next()
                    .is_some_and(|path| path.split('/').any(|component| component == "fd"))
            {
                // A computed process name or a path through a task directory
                // may still reach an open descriptor. Don't guess which one.
                self.descriptor(None);
            }
        }
    }

    fn descriptor(&mut self, descriptor: Option<u32>) {
        self.named = true;
        match descriptor {
            Some(descriptor) if descriptor < 128 => self.bits |= 1u128 << descriptor,
            _ => self.any = true,
        }
    }
}

fn skip_separators(mut text: &str) -> &str {
    loop {
        text = text.trim_start_matches('/');
        let Some(rest) = text.strip_prefix("./") else {
            return text;
        };
        text = rest;
    }
}

fn alias_word_end(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | ')' | '<' | '>' | '"' | '\'' | '`')
}

fn descriptor_number(number: &str) -> Option<u32> {
    let end = number
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(number.len());
    // An expansion or pattern after the digits can append more digits.
    number[..end]
        .parse::<u32>()
        .ok()
        .filter(|_| number[end..].chars().next().is_none_or(alias_word_end))
}

/// Whether `source`, with every quote and backslash removed, holds `/dev/`
/// or `/proc/` anywhere. Code a line runs is shell text inside one of
/// its words, so quoting inside that code (`bash -c 'echo x >
/// /dev/std"in"'`) hides an alias from the words as the line decodes them;
/// without its quotes the code shows the folder the alias lives in.
fn names_device_folder(source: &str) -> bool {
    let bare: String = source
        .chars()
        .filter(|ch| !matches!(ch, '"' | '\'' | '\\'))
        .collect();
    bare.contains("/dev/") || bare.contains("/proc/")
}

/// Whether the line opens a descriptor whose number bash stores in a
/// variable (`{fd}<f`).
fn names_descriptor_variable(source: &str) -> bool {
    source.match_indices('{').any(|(at, _)| {
        let rest = &source[at + 1..];
        let name_len = rest
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(rest.len());
        name_len > 0
            && rest[name_len..].starts_with('}')
            && rest[name_len + 1..].starts_with(['<', '>'])
    })
}
