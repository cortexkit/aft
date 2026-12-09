//! The working directory the scan follows through a line, and where a
//! directory change stops applying.
//!
//! Bash runs a subshell `( … )`, a command or process substitution, every
//! stage of a pipeline (`lastpipe` is off in `bash -c`) and a job started
//! with `&` in a child process, so a `cd`, `pushd` or `popd` there never
//! moves the shell that runs the rest of the line. A function body runs in
//! the directory it is called from, not where it is written. The scan walks
//! commands in source order, so it saves the directory when it enters one of
//! these and restores it when it leaves.
//!
//! A directory change can also fail (a missing folder, too many operands).
//! Bash then stays where it was, and after `;`, a newline or `||` it goes
//! on. Unless the line stops on that failure, a later relative path may be
//! read from either directory, so the scan keeps both and checks the path
//! against each.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

/// More possible directories than this count as an unknown directory.
const MAX_CANDIDATES: usize = 8;

/// One directory the shell may be in at this point of the line.
#[derive(Clone, PartialEq, Eq)]
struct Candidate {
    /// `None` when the scan can't tell.
    cwd: Option<PathBuf>,
    /// Directories saved by this line's own `pushd` commands, oldest first.
    stack: Vec<Option<PathBuf>>,
}

impl Candidate {
    fn unknown() -> Self {
        Self {
            cwd: None,
            stack: Vec::new(),
        }
    }
}

/// A change to the possible directories that applies once the scan reaches
/// byte `at`: the directories of a failed change rejoin (`add`), or the line
/// stopped on that failure and only the changed ones remain.
struct Pending {
    at: usize,
    add: bool,
    candidates: Vec<Candidate>,
}

/// The directories the shell may be in at the command the scan is at.
pub(super) struct TrackedCwd {
    candidates: Vec<Candidate>,
    pending: Vec<Pending>,
}

/// What follows a directory change when it fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The line goes on in either directory.
    Either,
    /// Only a success runs the commands up to byte `rejoin` (`cd X && a`);
    /// from there on a failure may have reached them too.
    SuccessUntil(usize),
    /// A failure runs only the command up to byte `end`, which ends the
    /// shell (`cd X || exit`); after it the change succeeded.
    GuardedUntil(usize),
}

impl TrackedCwd {
    pub(super) fn new(cwd: Option<PathBuf>) -> Self {
        Self {
            candidates: vec![Candidate {
                cwd,
                stack: Vec::new(),
            }],
            pending: Vec::new(),
        }
    }

    /// A copy for a child shell. Changes still waiting for a later part of
    /// the enclosing list can't happen inside it.
    fn child(&self) -> Self {
        Self {
            candidates: self.candidates.clone(),
            pending: Vec::new(),
        }
    }

    pub(super) fn is_unknown(&self) -> bool {
        self.candidates
            .iter()
            .any(|candidate| candidate.cwd.is_none())
    }

    /// The directories to resolve a relative path against, `None` standing
    /// for an unknown one. A path is checked against every known one even
    /// when another is unknown, so its folder asks stay.
    pub(super) fn bases(&self) -> Vec<Option<&Path>> {
        let mut out = Vec::new();
        for candidate in &self.candidates {
            let cwd = candidate.cwd.as_deref();
            if !out.contains(&cwd) {
                out.push(cwd);
            }
        }
        out
    }

    /// Something the scan can't follow may have changed directory.
    pub(super) fn forget(&mut self) {
        self.candidates = vec![Candidate::unknown()];
    }

    /// Applies a directory change to every possible directory, then keeps
    /// the old ones as well wherever a failure of the change can reach.
    pub(super) fn change(
        &mut self,
        outcome: Outcome,
        mut apply: impl FnMut(&mut Option<PathBuf>, &mut Vec<Option<PathBuf>>),
    ) {
        let old = std::mem::take(&mut self.candidates);
        for candidate in &old {
            let mut changed = candidate.clone();
            apply(&mut changed.cwd, &mut changed.stack);
            self.add(changed);
        }
        if self.candidates == old {
            return;
        }
        match outcome {
            Outcome::Either => self.add_all(old),
            Outcome::SuccessUntil(at) => self.pending.push(Pending {
                at,
                add: true,
                candidates: old,
            }),
            Outcome::GuardedUntil(at) => {
                let changed = self.candidates.clone();
                self.add_all(old);
                self.pending.push(Pending {
                    at,
                    add: false,
                    candidates: changed,
                });
            }
        }
    }

    /// Applies the pending changes that take effect before byte `at`.
    fn advance(&mut self, at: usize) {
        let mut due = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            if self.pending[index].at <= at {
                due.push(self.pending.remove(index));
            } else {
                index += 1;
            }
        }
        due.sort_by_key(|pending| pending.at);
        for pending in due {
            if !pending.add {
                self.candidates.clear();
            }
            self.add_all(pending.candidates);
        }
    }

    fn add_all(&mut self, candidates: Vec<Candidate>) {
        for candidate in candidates {
            self.add(candidate);
        }
    }

    fn add(&mut self, candidate: Candidate) {
        if self.candidates.contains(&candidate) {
            return;
        }
        if self.candidates.len() >= MAX_CANDIDATES {
            self.forget();
        } else {
            self.candidates.push(candidate);
        }
    }
}

/// How a failure of the directory change `node` (a simple command) reaches
/// the rest of its AND-OR list. `exits` tells whether a command ends the
/// shell.
pub(super) fn outcome(node: Node<'_>, exits: &dyn Fn(Node<'_>) -> bool) -> Outcome {
    let root = chain_root(node);
    let mut links = Vec::new();
    flatten(root, &mut links);
    let Some(index) = links
        .iter()
        .position(|link| matches!(link, Link::Operand(operand) if operand.id() == node.id()))
    else {
        return Outcome::Either;
    };
    // After `a || cd X`, a success of `a` skips the change and can still run
    // what follows, in the old directory. A pipe makes it a child shell.
    if !matches!(
        index.checked_sub(1).map(|at| &links[at]),
        None | Some(Link::And)
    ) {
        return Outcome::Either;
    }
    match links.get(index + 1) {
        Some(Link::And) => {
            // A failure skips every `&&` operand up to the next `||`.
            let rejoin = links[index + 1..]
                .iter()
                .position(|link| matches!(link, Link::Or))
                .and_then(|or| match links.get(index + 2 + or) {
                    Some(Link::Operand(operand)) => Some(operand.start_byte()),
                    _ => None,
                })
                .unwrap_or_else(|| root.end_byte());
            Outcome::SuccessUntil(rejoin)
        }
        Some(Link::Or) => match links.get(index + 2) {
            Some(Link::Operand(handler))
                if !matches!(links.get(index + 3), Some(Link::Pipe))
                    && ends_shell(*handler, exits) =>
            {
                Outcome::GuardedUntil(handler.end_byte())
            }
            _ => Outcome::Either,
        },
        _ => Outcome::Either,
    }
}

/// `exit`, or a `{ …; }` group whose last command is `exit`.
fn ends_shell(node: Node<'_>, exits: &dyn Fn(Node<'_>) -> bool) -> bool {
    match node.kind() {
        "command" => exits(node),
        "compound_statement" => {
            let mut cursor = node.walk();
            let last = node
                .named_children(&mut cursor)
                .filter(|child| child.kind() != "comment")
                .last();
            last.is_some_and(|last| ends_shell(last, exits))
        }
        _ => false,
    }
}

/// One AND-OR list with its pipelines, flattened the way bash groups them.
/// The grammar can nest a list inside a pipeline stage or a redirect's body,
/// so this follows the operators, not the tree.
enum Link<'tree> {
    Operand(Node<'tree>),
    Pipe,
    And,
    Or,
}

/// Whether `child` continues the list or pipeline that `parent` belongs to.
fn continues_chain(parent: Node<'_>, child: Node<'_>) -> bool {
    match parent.kind() {
        "list" | "pipeline" => child.is_named() && child.kind() != "comment",
        "redirected_statement" => parent.child_by_field_name("body") == Some(child),
        _ => false,
    }
}

fn chain_root(node: Node<'_>) -> Node<'_> {
    let mut top = node;
    while let Some(parent) = top.parent() {
        if !continues_chain(parent, top) {
            break;
        }
        top = parent;
    }
    top
}

fn flatten<'tree>(node: Node<'tree>, links: &mut Vec<Link<'tree>>) {
    match node.kind() {
        "list" | "pipeline" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                match child.kind() {
                    "|" | "|&" => links.push(Link::Pipe),
                    "&&" => links.push(Link::And),
                    "||" => links.push(Link::Or),
                    "comment" => {}
                    _ if child.is_named() => flatten(child, links),
                    _ => {}
                }
            }
        }
        "redirected_statement" if node.child_by_field_name("body").is_some() => {
            if let Some(body) = node.child_by_field_name("body") {
                flatten(body, links);
            }
        }
        _ => links.push(Link::Operand(node)),
    }
}

/// The nodes bash runs in a child process, by id: subshells, command and
/// process substitutions, each stage of a pipeline, and each job started
/// with `&`.
fn child_shells(root: Node<'_>) -> HashSet<usize> {
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "subshell" | "command_substitution" | "process_substitution"
        ) {
            out.insert(node.id());
        }
        let is_root = node
            .parent()
            .is_none_or(|parent| !continues_chain(parent, node));
        if is_root && matches!(node.kind(), "list" | "pipeline" | "redirected_statement") {
            let mut links = Vec::new();
            flatten(node, &mut links);
            for segment in links.split(|link| matches!(link, Link::And | Link::Or)) {
                if segment.iter().any(|link| matches!(link, Link::Pipe)) {
                    for link in segment {
                        if let Link::Operand(operand) = link {
                            out.insert(operand.id());
                        }
                    }
                }
            }
        }
        let mut cursor = node.walk();
        let mut last: Option<Node<'_>> = None;
        for child in node.children(&mut cursor) {
            if child.kind() == "&" && !child.is_named() {
                if let Some(job) = last.take() {
                    out.insert(job.id());
                }
            } else if child.is_named() && child.kind() != "comment" {
                last = Some(child);
            }
            stack.push(child);
        }
    }
    out
}

/// The function bodies and child shells the scan is inside, outermost
/// first. Each keeps the directories of the code around it, restored once
/// the scan leaves it.
pub(super) struct Scopes {
    open: Vec<(usize, TrackedCwd)>,
    child_shells: HashSet<usize>,
}

impl Scopes {
    pub(super) fn new(root: Node<'_>) -> Self {
        Self {
            open: Vec::new(),
            child_shells: child_shells(root),
        }
    }

    /// Switches `tracked` to the directories `node` runs in. A function
    /// body starts from `call_cwd`, the directory of every call, or an
    /// unknown one, with an empty `pushd` stack. A child shell starts from
    /// the directories around it. Leaving either restores those.
    pub(super) fn enter(
        &mut self,
        node: Node<'_>,
        call_cwd: Option<&Path>,
        tracked: &mut TrackedCwd,
    ) {
        let scopes = self.enclosing(node);
        let kept = self
            .open
            .iter()
            .zip(&scopes)
            .take_while(|((open, _), (scope, _))| open == scope)
            .count();
        while self.open.len() > kept {
            let Some((_, outer)) = self.open.pop() else {
                break;
            };
            *tracked = outer;
        }
        tracked.advance(node.start_byte());
        for (scope, function) in &scopes[kept..] {
            let inner = if *function {
                TrackedCwd::new(call_cwd.map(Path::to_owned))
            } else {
                tracked.child()
            };
            self.open.push((*scope, std::mem::replace(tracked, inner)));
        }
    }

    /// The scopes holding `node` (or being `node`), outermost first, as node
    /// ids, each marked `true` for a function body.
    fn enclosing(&self, node: Node<'_>) -> Vec<(usize, bool)> {
        let mut out = Vec::new();
        if self.child_shells.contains(&node.id()) {
            out.push((node.id(), false));
        }
        let mut child = node;
        while let Some(parent) = child.parent() {
            if parent.kind() == "function_definition"
                && parent.child_by_field_name("body") == Some(child)
            {
                out.push((parent.id(), true));
            }
            if self.child_shells.contains(&parent.id()) {
                out.push((parent.id(), false));
            }
            child = parent;
        }
        out.reverse();
        out
    }
}
