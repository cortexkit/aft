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
//!
//! A loop body runs again from wherever its previous pass ended. The scan
//! walks a body once, so when a body can change the directory of the shell
//! running the loop, an unknown directory joins the possible ones from the
//! start of the loop on: a path anywhere in the loop, or after it, may be
//! read from a directory a later pass started in.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

/// More possible directories than this count as an unknown directory.
const MAX_CANDIDATES: usize = 8;

/// The `pushd` stack of one possible shell state.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct DirStack {
    /// Directories saved by this line's own `pushd` commands, oldest first;
    /// `None` for one the scan can't tell.
    entries: Vec<Option<PathBuf>>,
    /// Whether the stack held nothing below `entries`. True for a shell the
    /// bash tool starts for this line; false once something the scan doesn't
    /// follow (a function body, a sourced file, an unmodelled stack edit) may
    /// have pushed directories of its own.
    bottom_known: bool,
}

/// What a `popd` without arguments does with a [`DirStack`].
pub(super) enum Popped {
    /// It returns to this directory (`None`: one the scan can't tell).
    To(Option<PathBuf>),
    /// The stack is empty, so `popd` fails and the shell stays.
    Empty,
    /// The scan can't tell what the stack holds.
    Unknown,
}

impl DirStack {
    pub(super) fn push(&mut self, dir: Option<PathBuf>) {
        self.entries.push(dir);
    }

    pub(super) fn pop(&mut self) -> Popped {
        match self.entries.pop() {
            Some(dir) => Popped::To(dir),
            None if self.bottom_known => Popped::Empty,
            None => Popped::Unknown,
        }
    }

    /// Something the scan doesn't follow may have changed the stack.
    pub(super) fn forget(&mut self) {
        self.entries.clear();
        self.bottom_known = false;
    }
}

/// One directory the shell may be in at this point of the line.
#[derive(Clone, PartialEq, Eq)]
struct Candidate {
    /// `None` when the scan can't tell.
    cwd: Option<PathBuf>,
    stack: DirStack,
}

impl Candidate {
    fn unknown() -> Self {
        Self {
            cwd: None,
            stack: DirStack::default(),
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
    /// `fresh_shell` is true when the line runs in a shell started for it,
    /// whose `pushd` stack starts empty.
    pub(super) fn new(cwd: Option<PathBuf>, fresh_shell: bool) -> Self {
        Self {
            candidates: vec![Candidate {
                cwd,
                stack: DirStack {
                    entries: Vec::new(),
                    bottom_known: fresh_shell,
                },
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

    /// Something the scan can't follow may have pushed directories.
    pub(super) fn forget_stacks(&mut self) {
        let old = std::mem::take(&mut self.candidates);
        for mut candidate in old {
            candidate.stack.forget();
            self.add(candidate);
        }
    }

    /// An unknown directory joins the possible ones; the known ones stay so
    /// their folder asks are kept.
    fn add_unknown(&mut self) {
        self.add(Candidate::unknown());
    }

    /// Applies a directory change to every possible directory, then keeps
    /// the old ones as well wherever a failure of the change can reach.
    pub(super) fn change(
        &mut self,
        outcome: Outcome,
        mut apply: impl FnMut(&mut Option<PathBuf>, &mut DirStack),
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
                    && root.kind() == "list"
                    && runs_whenever_reached(root)
                    && ends_shell(*handler, exits) =>
            {
                Outcome::GuardedUntil(handler.end_byte())
            }
            _ => Outcome::Either,
        },
        _ => Outcome::Either,
    }
}

/// Whether the list `node` runs every time the scan's walk passes it: it is
/// a statement of the line, of a child shell, or of a `{ …; }` group that
/// itself always runs. A list inside `if`, `case`, a loop, a function body,
/// an operand of `&&` or `||`, or a group with a redirect (which fails
/// before the group runs) may be skipped, and then the `cd` before `|| exit`
/// never happened while the line goes on.
fn runs_whenever_reached(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return true;
    };
    match parent.kind() {
        "program" | "subshell" | "command_substitution" => true,
        "compound_statement" => runs_whenever_reached(parent),
        _ => false,
    }
}

/// `exit`, or a `{ …; }` group whose last command is `exit`, with no
/// redirect on either (a redirect that fails skips the command and the
/// shell goes on) and not started as a background job (`exit &` ends only
/// that job).
fn ends_shell(node: Node<'_>, exits: &dyn Fn(Node<'_>) -> bool) -> bool {
    if has_redirect(node) {
        return false;
    }
    match node.kind() {
        "command" => exits(node),
        "compound_statement" => {
            let mut cursor = node.walk();
            let mut last = None;
            let mut backgrounded = false;
            for child in node.children(&mut cursor) {
                if child.kind() == "&" && !child.is_named() {
                    backgrounded = true;
                } else if child.is_named() && child.kind() != "comment" {
                    last = Some(child);
                    backgrounded = false;
                }
            }
            !backgrounded && last.is_some_and(|last| ends_shell(last, exits))
        }
        _ => false,
    }
}

/// Whether bash applies a redirect to `node` itself: one written on it, or
/// one on the statement whose body it is.
fn has_redirect(node: Node<'_>) -> bool {
    let wrapped = node.parent().is_some_and(|parent| {
        parent.kind() == "redirected_statement" && parent.child_by_field_name("body") == Some(node)
    });
    let mut cursor = node.walk();
    let own = node.children(&mut cursor).any(|child| {
        matches!(
            child.kind(),
            "file_redirect" | "heredoc_redirect" | "herestring_redirect"
        )
    });
    wrapped || own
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
pub(super) fn child_shells(root: Node<'_>) -> HashSet<usize> {
    child_processes(root, true)
}

/// The nodes bash runs at the same time as the code after them, by id:
/// each stage of a pipeline, each job started with `&`, and each process
/// substitution.
pub(super) fn concurrent_jobs(root: Node<'_>) -> HashSet<usize> {
    child_processes(root, false)
}

/// [`child_shells`], with subshells and command substitutions (which the
/// shell waits for) only when `waited` is set.
fn child_processes(root: Node<'_>, waited: bool) -> HashSet<usize> {
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let child = match node.kind() {
            "subshell" | "command_substitution" => waited,
            "process_substitution" => true,
            _ => false,
        };
        if child {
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

/// Whether `node` is a loop whose body bash may run more than once.
pub(super) fn is_loop(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "for_statement" | "c_style_for_statement" | "while_statement"
    )
}

/// The loops, by id, holding a command for which `changes_dir` is true and
/// that runs in the shell running the loop (not in a child shell or a
/// function body inside it).
fn loops_changing_directory(
    root: Node<'_>,
    child_shells: &HashSet<usize>,
    changes_dir: &dyn Fn(Node<'_>) -> bool,
) -> HashSet<usize> {
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "command" && changes_dir(node) {
            let mut current = node;
            while !child_shells.contains(&current.id()) {
                let Some(parent) = current.parent() else {
                    break;
                };
                if parent.kind() == "function_definition" {
                    break;
                }
                if is_loop(parent) {
                    out.insert(parent.id());
                }
                current = parent;
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    out
}

/// What holds a node the scan reaches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Enclosing {
    Function,
    ChildShell,
    /// A loop whose body can change directory.
    Loop,
}

/// The function bodies and child shells the scan is inside, outermost
/// first. Each keeps the directories of the code around it, restored once
/// the scan leaves it.
pub(super) struct Scopes {
    open: Vec<(usize, TrackedCwd)>,
    child_shells: HashSet<usize>,
    /// Loops whose body can change directory, by id.
    directory_loops: HashSet<usize>,
    /// The ones of those the scan has entered.
    entered_loops: HashSet<usize>,
}

impl Scopes {
    /// `changes_dir` tells whether a command can change the directory of
    /// the shell that runs it.
    pub(super) fn new(root: Node<'_>, changes_dir: &dyn Fn(Node<'_>) -> bool) -> Self {
        let child_shells = child_shells(root);
        Self {
            open: Vec::new(),
            directory_loops: loops_changing_directory(root, &child_shells, changes_dir),
            child_shells,
            entered_loops: HashSet::new(),
        }
    }

    /// Switches `tracked` to the directories `node` runs in. A function
    /// body starts from `call_cwd`, the directory of every call, or an
    /// unknown one, with a `pushd` stack the scan can't tell. A child shell
    /// starts from the directories around it. Leaving either restores
    /// those. Entering a loop whose body can change directory adds an
    /// unknown directory, which stays after the loop.
    pub(super) fn enter(
        &mut self,
        node: Node<'_>,
        call_cwd: Option<&Path>,
        tracked: &mut TrackedCwd,
    ) {
        let enclosing = self.enclosing(node);
        let kept = self
            .open
            .iter()
            .zip(
                enclosing
                    .iter()
                    .filter(|(_, kind)| *kind != Enclosing::Loop),
            )
            .take_while(|((open, _), (scope, _))| open == scope)
            .count();
        while self.open.len() > kept {
            let Some((_, outer)) = self.open.pop() else {
                break;
            };
            *tracked = outer;
        }
        tracked.advance(node.start_byte());
        // Walk outermost first so each loop's unknown directory reaches the
        // scopes opened inside it. A loop around a scope that stays open was
        // entered together with that scope.
        let mut scopes = 0;
        for (id, kind) in enclosing {
            match kind {
                Enclosing::Loop => {
                    if self.entered_loops.insert(id) {
                        tracked.add_unknown();
                    }
                }
                Enclosing::Function | Enclosing::ChildShell => {
                    scopes += 1;
                    if scopes <= kept {
                        continue;
                    }
                    let inner = if kind == Enclosing::Function {
                        TrackedCwd::new(call_cwd.map(Path::to_owned), false)
                    } else {
                        tracked.child()
                    };
                    self.open.push((id, std::mem::replace(tracked, inner)));
                }
            }
        }
    }

    /// What holds `node` (or is `node`, for a child shell), outermost
    /// first, by node id. A loop counts only around `node`: a loop's own
    /// redirects are opened once, before it runs.
    fn enclosing(&self, node: Node<'_>) -> Vec<(usize, Enclosing)> {
        let mut out = Vec::new();
        if self.child_shells.contains(&node.id()) {
            out.push((node.id(), Enclosing::ChildShell));
        }
        let mut child = node;
        while let Some(parent) = child.parent() {
            if parent.kind() == "function_definition"
                && parent.child_by_field_name("body") == Some(child)
            {
                out.push((parent.id(), Enclosing::Function));
            }
            if self.child_shells.contains(&parent.id()) {
                out.push((parent.id(), Enclosing::ChildShell));
            }
            if self.directory_loops.contains(&parent.id()) {
                out.push((parent.id(), Enclosing::Loop));
            }
            child = parent;
        }
        out.reverse();
        out
    }
}
