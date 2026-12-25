//! Where a program named without a `/` runs from once the line changes
//! `PATH`.
//!
//! Bash looks a bare program name up in the folders `PATH` lists. A line
//! that sets `PATH` (`PATH=.:$PATH; cat`, `PATH=bin cat`) can make such a
//! name run a file the line or the project holds, which the rules would
//! see only under the known program's name. After such a change a bare
//! name is no longer taken for the known program (see `line_order`), and
//! the scan also asks for the program by each place it may run from, as
//! for a program written as a path (`./cat`).

use std::cell::RefCell;
use std::path::Path;

use tree_sitter::Node;

use super::indirect::ShellSyntax;

/// The `PATH` a command looks its program up in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Lookup {
    /// The one the line started with.
    Unchanged,
    /// One the line may have changed, by adding these folders, as written
    /// (an empty one is the working directory).
    Folders(Vec<String>),
    /// One the line may have changed in a way the scan can't read.
    Unknown,
}

impl Lookup {
    /// Whether the line may have changed it.
    pub(super) fn changed(&self) -> bool {
        *self != Lookup::Unchanged
    }

    /// Both lookups' folders: either change may have been made.
    fn join(self, other: Lookup) -> Lookup {
        match (self, other) {
            (Lookup::Unknown, _) | (_, Lookup::Unknown) => Lookup::Unknown,
            (Lookup::Unchanged, other) | (other, Lookup::Unchanged) => other,
            (Lookup::Folders(mut folders), Lookup::Folders(more)) => {
                for folder in more {
                    if !folders.contains(&folder) {
                        folders.push(folder);
                    }
                }
                Lookup::Folders(folders)
            }
        }
    }
}

thread_local! {
    /// The `PATH` that nested code (a `sh -c` script, an `xargs` command)
    /// gets from the command that runs it. Set only while that code is
    /// scanned.
    static INHERITED: RefCell<Lookup> = const { RefCell::new(Lookup::Unchanged) };
}

/// Runs `scan` with `lookup` as the `PATH` the code it reads starts with.
pub(super) fn inheriting<T>(lookup: Lookup, scan: impl FnOnce() -> T) -> T {
    /// Puts back the enclosing code's `PATH`, also when `scan` panics.
    struct Restore(Option<Lookup>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                INHERITED.with(|inherited| *inherited.borrow_mut() = previous);
            }
        }
    }
    let previous = INHERITED.with(|inherited| inherited.replace(lookup));
    let _restore = Restore(Some(previous));
    scan()
}

/// A change of `PATH` in the line.
struct Change {
    /// Where it is written.
    start: usize,
    /// The command (by node id) whose own `PATH` an assignment before it
    /// sets; `None` when the change stays for the rest of the shell.
    only_for: Option<usize>,
    lookup: Lookup,
}

/// The `PATH` changes of one line.
pub(super) struct PathChanges {
    changes: Vec<Change>,
    /// `PATH=` words a command passes to the code it runs (`env PATH=. x`),
    /// by the command's node id.
    launches: Vec<(usize, Lookup)>,
    inherited: Lookup,
}

impl PathChanges {
    /// The changes in the line below `root`. `persists` tells whether the
    /// assignments before a command stay set after it: they do for a
    /// special builtin and a function call in POSIX mode.
    pub(super) fn new(root: Node<'_>, source: &str, persists: impl Fn(Node<'_>) -> bool) -> Self {
        let mut changes = Vec::new();
        let mut launches = Vec::new();
        for node in super::heredoc::preorder(root) {
            let lookup = match node.kind() {
                "variable_assignment" if assigns_path(node, source) => {
                    let lookup = node
                        .child_by_field_name("value")
                        .map_or(Lookup::Folders(vec![String::new()]), |value| {
                            folders(text(value, source))
                        });
                    let only_for = node
                        .parent()
                        .filter(|parent| parent.kind() == "command" && !persists(*parent))
                        .map(|parent| parent.id());
                    changes.push(Change {
                        start: node.start_byte(),
                        only_for,
                        lookup,
                    });
                    continue;
                }
                "for_statement" | "c_style_for_statement" => node
                    .child_by_field_name("variable")
                    .filter(|variable| text(*variable, source) == "PATH")
                    .map(|_| Lookup::Unknown),
                "expansion" => {
                    let raw = text(node, source);
                    (raw.starts_with("${PATH=") || raw.starts_with("${PATH:="))
                        .then_some(Lookup::Unknown)
                }
                // `local PATH` and `declare PATH` in a function make an
                // empty local one; `unset PATH`, `read PATH`, `wait -p PATH`
                // and the like set or remove it.
                "unset_command" | "declaration_command" => {
                    let keeps = node
                        .child(0)
                        .is_some_and(|head| matches!(text(head, source), "export" | "readonly"));
                    let mut cursor = node.walk();
                    (!keeps && names_path(node.named_children(&mut cursor), source))
                        .then_some(Lookup::Unknown)
                }
                "command" => {
                    let head = node.child_by_field_name("name").and_then(|name| {
                        crate::bash_parse::decode_literal_word(text(name, source))
                    });
                    // The launcher model also reads words after file redirect
                    // targets and heredoc openers. The permission scan rejects
                    // commands whose word boundaries cannot be recovered.
                    let Some(mut args) = super::redirect_args::arguments(node, source) else {
                        continue;
                    };
                    args.extend(super::heredoc_args::after_opener(node));
                    if head.as_deref().is_some_and(writes_names)
                        && names_path(args.iter().copied(), source)
                    {
                        Some(Lookup::Unknown)
                    } else {
                        for word in args {
                            if let Some(lookup) = passed_path(text(word, source)) {
                                launches.push((node.id(), lookup));
                            }
                        }
                        None
                    }
                }
                _ => None,
            };
            if let Some(lookup) = lookup {
                changes.push(Change {
                    start: node.start_byte(),
                    only_for: None,
                    lookup,
                });
            }
        }
        Self {
            changes,
            launches,
            inherited: INHERITED.with(|inherited| inherited.borrow().clone()),
        }
    }

    /// The `PATH` the command `node` looks its program up in: the one the
    /// line started with, unless a change written before it (or anywhere,
    /// when it may run again after later code) or an assignment before the
    /// command itself has been made.
    pub(super) fn lookup(&self, node: Node<'_>) -> Lookup {
        let again = super::line_order::runs_again(node);
        let mut lookup = self.inherited.clone();
        for change in &self.changes {
            if super::scan_limit::expired() {
                break;
            }
            let applies = again
                || match change.only_for {
                    Some(command) => command == node.id(),
                    None => change.start < node.start_byte(),
                };
            if applies {
                lookup = lookup.join(change.lookup.clone());
            }
        }
        lookup
    }

    /// The `PATH` that code the command `node` runs starts with: its own,
    /// with any `PATH=` word it passes on (`env PATH=. x`).
    pub(super) fn launch(&self, node: Node<'_>) -> Lookup {
        self.launches
            .iter()
            .filter(|(command, _)| *command == node.id())
            .fold(self.lookup(node), |lookup, (_, more)| {
                lookup.join(more.clone())
            })
    }
}

fn text<'source>(node: Node<'_>, source: &'source str) -> &'source str {
    &source[node.byte_range()]
}

fn assigns_path(node: Node<'_>, source: &str) -> bool {
    node.child_by_field_name("name")
        .is_some_and(|name| text(name, source) == "PATH")
}

/// Builtins that set or remove the variables their words name.
fn writes_names(head: &str) -> bool {
    matches!(
        head,
        "read"
            | "wait"
            | "unset"
            | "mapfile"
            | "readarray"
            | "getopts"
            | "printf"
            | "declare"
            | "typeset"
            | "local"
    )
}

/// Whether one of the words is `PATH` (or an option ending in
/// `vPATH`, as `printf -vPATH`).
fn names_path<'tree>(words: impl Iterator<Item = Node<'tree>>, source: &str) -> bool {
    words
        .filter_map(|child| crate::bash_parse::decode_literal_word(text(child, source)))
        .any(|word| word == "PATH" || word.starts_with('-') && word.ends_with("vPATH"))
}

/// The folders a `PATH=` word that a command passes on adds (`env PATH=.
/// x`), from its raw text; `None` for another word.
fn passed_path(raw: &str) -> Option<Lookup> {
    if let Some(value) = raw.strip_prefix("PATH=") {
        return Some(folders(value));
    }
    if let Some(value) = raw.strip_prefix("\"PATH=") {
        return Some(folders(&format!("\"{value}")));
    }
    let value = crate::bash_parse::decode_literal_word(raw)?
        .strip_prefix("PATH=")?
        .to_owned();
    Some(folders(&super::indirect::quote(&value)))
}

/// The folders a `PATH` value word adds, read from its raw text: the
/// entries between colons, without the ones that are only the old `PATH`
/// (`$PATH`, `${PATH}`). An entry must be literal, or a tilde prefix or
/// `$HOME` before literal text; anything else is `Unknown`.
fn folders(raw: &str) -> Lookup {
    let raw = raw.replace("${PATH}", "$PATH").replace("${HOME}", "$HOME");
    if raw.contains(['\\', '`']) || raw.contains("$(") || raw.contains("${") {
        return Lookup::Unknown;
    }
    // Split at every colon (quoted ones separate entries too), closing an
    // open quote at the end of an entry and opening it again after.
    let mut entries = Vec::new();
    let mut entry = String::new();
    let mut quote = None;
    for ch in raw.chars() {
        match (ch, quote) {
            ('\'' | '"', None) => quote = Some(ch),
            ('\'' | '"', Some(open)) if open == ch => quote = None,
            (':', _) => {
                if let Some(open) = quote {
                    entry.push(open);
                    entries.push(std::mem::take(&mut entry));
                    entry.push(open);
                } else {
                    entries.push(std::mem::take(&mut entry));
                }
                continue;
            }
            _ => {}
        }
        entry.push(ch);
    }
    if quote.is_some() {
        return Lookup::Unknown;
    }
    entries.push(entry);
    let mut folders = Vec::new();
    for entry in entries {
        if entry.replace('"', "") == "$PATH" {
            continue;
        }
        let folder = if entry.replace(['"', '\''], "").is_empty() {
            String::new()
        } else if let Some(text) = crate::bash_parse::decode_literal_word(&entry) {
            text
        } else {
            match super::scan::expanded_text(&entry, None) {
                Ok(text) => text,
                Err(_) => return Lookup::Unknown,
            }
        };
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    if folders.is_empty() {
        Lookup::Unchanged
    } else {
        Lookup::Folders(folders)
    }
}

/// Bash builtin names, including ones whose spelling a launcher may use
/// to run an external executable. Local `exec` cannot safely reparse one
/// of these names as a shell command.
pub(super) fn bash_builtin_name(name: &str) -> bool {
    bash_posix_path_exemption(name)
        || matches!(
            name,
            "bind"
                | "builtin"
                | "caller"
                | "compgen"
                | "complete"
                | "compopt"
                | "declare"
                | "dirs"
                | "disown"
                | "enable"
                | "help"
                | "history"
                | "let"
                | "logout"
                | "mapfile"
                | "popd"
                | "pushd"
                | "readarray"
                | "shopt"
                | "source"
                | "suspend"
                | "typeset"
        )
}

pub(super) fn skips_path_lookup(name: &str, syntax: ShellSyntax) -> bool {
    if syntax != ShellSyntax::Bun {
        return bash_posix_path_exemption(name);
    }
    // Bun Shell 1.4.4's builtin table (src/runtime/shell/Builtin.rs).
    // Its cat and cp can be disabled on POSIX, so check their paths as well.
    matches!(
        name,
        "true"
            | "false"
            | "pwd"
            | "exit"
            | "basename"
            | "dirname"
            | "cd"
            | "echo"
            | "export"
            | "mv"
            | "rm"
            | "which"
            | "ls"
            | "mkdir"
            | "touch"
            | "seq"
            | "yes"
    )
}

/// Keep the existing Bash and POSIX exemptions. A launcher may run an
/// executable even when a direct Bash command would use a builtin.
fn bash_posix_path_exemption(name: &str) -> bool {
    matches!(
        name,
        "." | ":"
            | "["
            | "alias"
            | "bg"
            | "break"
            | "cd"
            | "command"
            | "continue"
            | "echo"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "false"
            | "fc"
            | "fg"
            | "getopts"
            | "hash"
            | "jobs"
            | "kill"
            | "local"
            | "printf"
            | "pwd"
            | "read"
            | "readonly"
            | "return"
            | "set"
            | "shift"
            | "test"
            | "times"
            | "trap"
            | "true"
            | "type"
            | "ulimit"
            | "umask"
            | "unalias"
            | "unset"
            | "wait"
    )
}

/// Special builtins, whose preceding assignments stay set in POSIX mode.
pub(super) fn special_builtin(name: &str) -> bool {
    matches!(
        name,
        "." | ":"
            | "break"
            | "continue"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "readonly"
            | "return"
            | "set"
            | "shift"
            | "source"
            | "times"
            | "trap"
            | "unset"
    )
}

/// Whether a file may be written at `folder` (a physical path): the folder
/// is writable, or it doesn't exist and the nearest existing folder above
/// it is.
pub(super) fn writable(folder: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Some(existing) = folder
            .ancestors()
            .find(|path| path.symlink_metadata().is_ok())
        else {
            return true;
        };
        let Ok(path) = std::ffi::CString::new(existing.as_os_str().as_bytes()) else {
            return true;
        };
        // SAFETY: `path` is a NUL-terminated string that lives for the call.
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = folder;
        true
    }
}
