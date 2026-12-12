//! Which commands of a line may run before or after another one, and what
//! the ones before may have changed.
//!
//! The scan reads a line in written order, but bash may run a command
//! later than one written after it (a job started with `&`, a pipeline
//! stage, a loop's next pass, a function called later), and code that a
//! nested shell runs may follow commands the nested scan never sees. Some
//! readings depend on what the folders hold when a command runs: a `cd`
//! through a symlink and `..` (bash falls back to the physical path when
//! the folded one can't be entered), and where `ln` puts a link (into the
//! last operand when that is a folder). A command that removes, renames or
//! creates names can change both.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use super::path_resolution::{path_starts_with, FOLD_CASE};

/// Programs and builtins known never to create, remove, rename or link a
/// name, or to change who may enter a folder: they only read files and
/// print. Every other command may change names (`zip -m` and `trash`
/// remove them, `rename` renames them, `patch` and `git apply` can create
/// symlinks, a build tool or an interpreter can do anything), so a name a
/// later command relies on is no longer settled once one of them may have
/// run. A redirect only writes a file's contents, which never turns a
/// folder into something else.
const NAME_KEEPERS: &[&str] = &[
    // Readers and text tools.
    "cat",
    "head",
    "tail",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "wc",
    "ls",
    "echo",
    "printf",
    "true",
    "false",
    "test",
    "[",
    "pwd",
    "cut",
    "tr",
    "uniq",
    "sort",
    "diff",
    "cmp",
    "comm",
    "jq",
    "nl",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "stat",
    "file",
    "which",
    "du",
    "df",
    "date",
    "sleep",
    "id",
    "uname",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "shasum",
    // Shell builtins that change only the shell's own state.
    "cd",
    "pushd",
    "popd",
    ":",
    "export",
    "local",
    "declare",
    "typeset",
    "readonly",
    "unset",
    "read",
    "shift",
    "return",
    "exit",
    "wait",
    "type",
];

/// Whether the program (or builtin) `head` may create, remove, rename or
/// link names (see [`NAME_KEEPERS`]).
pub(super) fn may_change_names(head: &str) -> bool {
    !NAME_KEEPERS.contains(&head)
}

/// Changers whose path operands name everything they change: each
/// operand's own name and the names below it.
const CHANGE_AT_OPERANDS: &[&str] = &[
    "mkdir", "touch", "rm", "rmdir", "unlink", "truncate", "shred",
];

/// Changers that may also put names into an operand that is a folder, or
/// take a folder's permissions away from everything below it.
const CHANGE_AROUND_OPERANDS: &[&str] = &[
    "mv", "cp", "install", "ln", "link", "chmod", "chown", "chgrp",
];

/// Whether the operands of the changer `head` tell what it changes, and
/// whether that includes the folders that hold them (see
/// [`Changed::Path`]); `None` when they don't.
pub(super) fn operand_changes(head: &str) -> Option<bool> {
    if CHANGE_AT_OPERANDS.contains(&head) {
        Some(false)
    } else if CHANGE_AROUND_OPERANDS.contains(&head) {
        Some(true)
    } else {
        None
    }
}

/// What a command that changes names may have changed.
pub(super) enum Changed {
    /// Any name: the scan can't tell which.
    Anything,
    /// The name `path` and the names below it; with `around`, also the
    /// names in the folders that hold it.
    Path { path: PathBuf, around: bool },
}

impl Changed {
    /// Whether this change may affect the name `target`.
    fn reaches(&self, target: &Path) -> bool {
        match self {
            Changed::Anything => true,
            Changed::Path { path, around } => {
                path_starts_with(path, target, FOLD_CASE)
                    || (*around && path_starts_with(target, path, FOLD_CASE))
            }
        }
    }
}

pub(super) struct LineOrder {
    /// Byte ranges of the commands that may change names.
    changers: Vec<(usize, usize)>,
    /// Nodes, by id, that run at the same time as the code after them.
    concurrent: HashSet<usize>,
    /// The line runs inside another one, whose earlier commands the scan
    /// doesn't see here.
    nested: bool,
    /// What the changers the scan has passed may have changed.
    changed: Vec<Changed>,
}

impl LineOrder {
    /// `commands` are the line's simple commands with whether each may
    /// change names.
    pub(super) fn new<'tree>(
        root: Node<'tree>,
        commands: impl IntoIterator<Item = (Node<'tree>, bool)>,
        nested: bool,
    ) -> Self {
        Self {
            changers: commands
                .into_iter()
                .filter(|(_, changes)| *changes)
                .map(|(node, _)| (node.start_byte(), node.end_byte()))
                .collect(),
            concurrent: super::tracked_cwd::concurrent_jobs(root),
            nested,
            changed: Vec::new(),
        }
    }

    /// Notes what a changer the scan just passed may have changed.
    pub(super) fn record(&mut self, changed: Vec<Changed>) {
        self.changed.extend(changed);
    }

    /// Whether the names `targets` (spellings of one place) are on disk
    /// when `node` runs as they are now: no changer that reaches them may
    /// have run before. Changers written before `node` count by what they
    /// change (the scan has recorded them); others only run before it in a
    /// loop, a job or a pipeline stage, and then count whatever they change.
    pub(super) fn settled(&self, node: Node<'_>, targets: &[&Path]) -> bool {
        if self.nested {
            return false;
        }
        let own = (node.start_byte(), node.end_byte());
        let later_runs_first = self.changers.iter().any(|&(start, end)| {
            if (start, end) == own {
                return runs_again(node);
            }
            start > node.start_byte() && (runs_again(node) || self.delayed(node, start, end))
        });
        !later_runs_first
            && !self
                .changed
                .iter()
                .any(|changed| targets.iter().any(|target| changed.reaches(target)))
    }

    /// Whether `node` may run after a command written after it: it sits in
    /// a job or a pipeline stage that runs at the same time as that
    /// command.
    pub(super) fn later_may_run_before(&self, node: Node<'_>, later: &[Node<'_>]) -> bool {
        later.iter().any(|other| {
            other.start_byte() >= node.end_byte()
                && self.delayed(node, other.start_byte(), other.end_byte())
        })
    }

    /// Whether a command written before `node` may run after it.
    pub(super) fn earlier_may_run_after(&self, node: Node<'_>, earlier: &[Node<'_>]) -> bool {
        earlier.iter().any(|other| {
            other.start_byte() < node.start_byte()
                && self.delayed(*other, node.start_byte(), node.end_byte())
        })
    }

    /// Whether `node` sits in a job or pipeline stage that runs at the same
    /// time as later code and doesn't hold the bytes `start..end`.
    fn delayed(&self, node: Node<'_>, start: usize, end: usize) -> bool {
        let mut current = Some(node);
        while let Some(at) = current {
            if self.concurrent.contains(&at.id())
                && !(at.start_byte() <= start && end <= at.end_byte())
            {
                return true;
            }
            current = at.parent();
        }
        false
    }
}

/// Whether a command may run again after commands written after it: it
/// sits in a loop or a function body.
pub(super) fn runs_again(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(node) = parent {
        if matches!(
            node.kind(),
            "for_statement" | "c_style_for_statement" | "while_statement" | "function_definition"
        ) {
            return true;
        }
        parent = node.parent();
    }
    false
}
