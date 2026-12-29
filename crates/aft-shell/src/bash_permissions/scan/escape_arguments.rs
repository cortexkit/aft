use std::cell::RefCell;

mod unplaced_text;

use super::super::{
    created_links, function_scope, heredoc_args::HeredocArgs, msys_path, redirect_args,
};
use super::recursive_operands::copy_landing;
use super::{AccessGrant, AccessOperation, GrantKind, Path, PathBuf};
use crate::bash_parse::{decode_escape_argument_word, decode_literal_word};
use tree_sitter::Node;

#[derive(Default)]
struct Capture {
    candidates: Vec<AccessGrant>,
    written: Vec<AccessGrant>,
    /// Set while collecting from a folder the command may only be in: a path
    /// that does not exist there adds nothing.
    only_existing: bool,
    /// A relative argument whose folder the scan cannot place at all.
    unplaced_relative: bool,
    unplaced_text: Vec<String>,
    /// What the line now read gives to its variables.
    #[cfg(unix)]
    values: std::rc::Rc<super::expanded_line::Values>,
}

/// What the escape capture found (see [`capture_escape_argument_report`]).
#[derive(Debug, Default)]
pub struct EscapeArgumentReport {
    pub targets: Vec<AccessGrant>,
    pub written: Vec<AccessGrant>,
    /// A literal relative argument of a command whose working folder the
    /// scan can neither name nor guess, or a scan that stopped early. The
    /// person has to decide about such a command.
    pub unplaced_relative: bool,
    /// The parts of the line whose working folder isn't certain, and the words
    /// in them as the shell reads them. A relative path in them may name a
    /// protected place that no folder known here leads to.
    pub unplaced_text: Vec<String>,
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

struct Restore(Option<Capture>);

impl Drop for Restore {
    fn drop(&mut self) {
        CAPTURE.replace(self.0.take());
    }
}

/// Collect literal targets for the protected-path check before a Run once
/// card, without turning generic arguments into shell permission asks.
pub fn capture_escape_argument_targets<T>(scan: impl FnOnce() -> T) -> (T, Vec<AccessGrant>) {
    let (result, targets, _) = capture_escape_argument_check(scan);
    (result, targets)
}

/// Also return the paths written inside the argument words (see
/// `written_paths`), kept apart from the whole words so that the caller can
/// check them only where it decides to. An argv expansion contributes no
/// literal path; the card shows it as written.
pub fn capture_escape_argument_check<T>(
    scan: impl FnOnce() -> T,
) -> (T, Vec<AccessGrant>, Vec<AccessGrant>) {
    let (result, report) = capture_escape_argument_report(scan);
    (result, report.targets, report.written)
}

/// Also report whether a relative argument could not be placed in any folder.
pub fn capture_escape_argument_report<T>(scan: impl FnOnce() -> T) -> (T, EscapeArgumentReport) {
    let _restore = Restore(CAPTURE.replace(Some(Capture::default())));
    let result = scan();
    let capture = CAPTURE
        .take()
        .expect("the escape argument capture is active");
    (
        result,
        EscapeArgumentReport {
            targets: capture.candidates,
            written: capture.written,
            unplaced_relative: capture.unplaced_relative,
            unplaced_text: capture.unplaced_text,
        },
    )
}

pub(in crate::bash_permissions) fn active() -> bool {
    // Paths are resolved while the capture is being added to.
    CAPTURE.with(|state| state.try_borrow().map_or(true, |state| state.is_some()))
}

pub(super) fn collect<'a>(args: impl IntoIterator<Item = &'a str>, cwd: Option<&Path>) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.collect(args, cwd, None);
        }
    });
}

/// Apply the same option and path rules to argv the shell already produced.
/// Quotes, dollar signs and wildcards in those arguments are literal bytes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn literal_argv_targets<'a>(
    args: impl IntoIterator<Item = &'a str>,
    cwd: &Path,
) -> Vec<AccessGrant> {
    let mut capture = Capture::default();
    let mut options = true;
    for arg in args {
        if options && arg == "--" {
            options = false;
        } else if !arg.is_empty() && !(options && arg == "-") {
            for value in argument_values(arg, options) {
                capture.path(value, Some(cwd), false);
            }
        }
    }
    capture.candidates
}

pub(super) fn collect_command(
    head: Option<&str>,
    words: &[&str],
    cwd: Option<&Path>,
    settled: created_links::Settled<'_>,
) {
    CAPTURE.with_borrow_mut(|state| {
        let Some(state) = state else { return };
        let destination =
            head.and_then(|head| copy_landing::escape_destination(head, words, cwd, settled));
        state.collect(
            words.iter().copied(),
            cwd,
            destination
                .as_ref()
                .map(|(index, text, _)| (*index, text.as_str())),
        );
        if let Some((_, _, targets)) = destination {
            state.candidates.extend(targets);
        }
    });
}

/// Where the directory walker places each command of a line, for commands the
/// escape check cannot otherwise place. Built once per scanned line.
pub(super) struct Placements<'tree> {
    by_range: std::collections::HashMap<std::ops::Range<usize>, Placement>,
    /// The commands that may move the shell to a folder the walker cannot
    /// follow. A command the walker cannot place counts as lost only when
    /// one of these can run before it; otherwise it runs in the starting
    /// folder, and the walker only lost track inside a loop or a branch. A
    /// command in a function body runs where the function is called, and
    /// the call itself counts as such a change, so the body is left out.
    unfollowed: Vec<Node<'tree>>,
    /// The nodes bash runs in a child process (see
    /// `tracked_cwd::child_shells`); a folder change inside one moves only
    /// that child.
    child_shells: std::collections::HashSet<usize>,
    repeated: std::collections::HashMap<usize, RepeatedPlacements>,
    start: Option<PathBuf>,
    #[cfg(unix)]
    values: std::rc::Rc<super::expanded_line::Values>,
}

enum RepeatedChange {
    Absolute(PathBuf),
    Unfollowable,
}

#[derive(Default)]
struct RepeatedPlacements {
    opaque: bool,
    absolute: std::collections::BTreeSet<PathBuf>,
}

#[derive(Default)]
struct Placement {
    known: Vec<PathBuf>,
    guesses: Vec<PathBuf>,
    unplaced: bool,
}

impl<'tree> Placements<'tree> {
    pub(super) fn new(
        root: Node<'tree>,
        source: &str,
        commands: &[Node<'tree>],
        cwd: Option<&Path>,
        cdpath: bool,
    ) -> Self {
        let head = |node: Node<'_>| {
            node.child_by_field_name("name")
                .and_then(|head| decode_literal_word(super::node_text(source, head)))
        };
        let functions = function_scope::definitions(root, source);
        let is_function = |head: &str| functions.iter().any(|(name, _)| *name == head);
        let mut by_range = std::collections::HashMap::<_, Placement>::new();
        if let Some(cwd) = cwd {
            super::walk_shell_commands_with_effects(
                source,
                cwd,
                &[],
                &Path::is_dir,
                &|node| {
                    head(node).is_none_or(|head| {
                        matches!(head.as_str(), "builtin" | "command" | "trap" | "enable")
                            || (cdpath && matches!(head.as_str(), "cd" | "pushd"))
                            || is_function(&head)
                    })
                },
                &|node| {
                    head(node).is_some_and(|head| computed_stack_arguments(&head, node, source))
                },
                &mut |node, folder, guesses| {
                    if node.kind() != "command" {
                        return;
                    }
                    let placement = by_range.entry(node.byte_range()).or_default();
                    let add = |into: &mut Vec<PathBuf>, folder: &Path| {
                        if !into.iter().any(|known| known == folder) {
                            into.push(folder.to_owned());
                        }
                    };
                    match folder {
                        Some(folder) => add(&mut placement.known, folder),
                        None if guesses.is_empty() => placement.unplaced = true,
                        None => {
                            for guess in guesses {
                                add(&mut placement.guesses, guess);
                            }
                        }
                    }
                },
            );
        }
        let unfollowed = commands
            .iter()
            .copied()
            .filter(|&node| {
                !inside(node, &["function_definition"])
                    && changes_folder_unfollowably(node, source, cdpath, &is_function)
            })
            .collect();
        let child_shells = super::super::tracked_cwd::child_shells(root);
        let mut repeated = std::collections::HashMap::<_, RepeatedPlacements>::new();
        for (scope, change) in commands.iter().filter_map(|&node| {
            let head = head(node)?;
            if is_function(&head) {
                return None;
            }
            let (scope, in_function) = repeating_shell(root, node, &child_shells)?;
            let change = repeated_directory_change(node, source, &head)?;
            // A function's unfollowable effects are already accounted
            // for at its calls. Defining it does not move the caller.
            if in_function && matches!(change, RepeatedChange::Unfollowable) {
                return None;
            }
            Some((scope, change))
        }) {
            let placement = repeated.entry(scope.id()).or_default();
            match change {
                RepeatedChange::Absolute(folder) => {
                    placement.absolute.insert(folder);
                }
                RepeatedChange::Unfollowable => placement.opaque = true,
            }
        }
        Self {
            by_range,
            unfollowed,
            child_shells,
            repeated,
            start: cwd.map(Path::to_owned),
            #[cfg(unix)]
            values: std::rc::Rc::new(super::expanded_line::Values::of(root, source)),
        }
    }

    /// Read variables as this line gives them. A script inside the line has
    /// placements of its own.
    fn enter(&self) {
        #[cfg(unix)]
        CAPTURE.with_borrow_mut(|state| {
            if let Some(state) = state {
                state.values = self.values.clone();
            }
        });
    }

    /// Collect `node`'s arguments with `collect` in every folder the walker
    /// names for it, and in every folder it guesses plus the starting folder,
    /// where only paths that exist count. A command the walker cannot place
    /// after a folder change it could not follow may still run in the starting
    /// folder, where `source .venv/bin/activate` leaves the shell, but it can
    /// run anywhere else, so its relative operand is reported as unplaced.
    pub(super) fn collect(
        &self,
        node: Node<'_>,
        words: &[&str],
        mut collect: impl FnMut(Option<&Path>),
    ) {
        self.enter();
        let unplaced = Placement {
            unplaced: true,
            ..Placement::default()
        };
        let placement = self.by_range.get(&node.byte_range()).unwrap_or(&unplaced);
        let lost = placement.unplaced
            && self
                .unfollowed
                .iter()
                .any(|&change| may_run_before(change, node, &self.child_shells));
        for folder in &placement.known {
            collect(Some(folder));
        }
        let mut possible: Vec<&Path> = placement.guesses.iter().map(PathBuf::as_path).collect();
        if !possible.is_empty() || placement.unplaced {
            possible.extend(self.start.as_deref());
        }
        set_only_existing(true);
        for folder in possible {
            collect(Some(folder));
        }
        set_only_existing(false);
        if placement.unplaced {
            // Absolute paths still resolve wherever the command runs.
            collect(None);
            if lost && has_relative_argument_value(words) {
                mark_unplaced_relative();
            }
        }
        self.collect_repeated(node, words, collect);
    }

    /// Collect the wildcards in the values that the line gives to variables
    /// or to a `for` loop, in every folder the line may be in: a later word
    /// passes them on as `$f`. Collect the paths in the other values too: a
    /// program may open the file that `KUBECONFIG=…` names. Also collect the
    /// text that no known folder belongs to.
    pub(super) fn collect_values(&self, root: Node<'_>, source: &str) {
        self.enter();
        self.collect_unplaced_text(root, source);
        let mut folders: Vec<&Path> = self
            .by_range
            .values()
            .flat_map(|placement| placement.known.iter().chain(&placement.guesses))
            .map(PathBuf::as_path)
            .chain(self.start.as_deref())
            .collect();
        folders.sort_unstable();
        folders.dedup();
        for node in super::super::heredoc::preorder(root) {
            if !matches!(
                node.kind(),
                "for_statement" | "variable_assignment" | "array"
            ) {
                continue;
            }
            let mut cursor = node.walk();
            for value in node.named_children(&mut cursor) {
                let word = super::node_text(source, value);
                if matches!(value.kind(), "do_group" | "array") {
                    continue;
                }
                if node.kind() == "variable_assignment" {
                    if let Some(word) = home_word(word) {
                        collect_written(&word, None, false);
                    } else if let Ok(Some(word)) = decode_escape_argument_word(word) {
                        for folder in &folders {
                            let guessed = self.start.as_deref() != Some(folder);
                            collect_written(&word, Some(folder), guessed);
                        }
                    }
                }
                if !word.contains(['*', '?', '[']) {
                    continue;
                }
                CAPTURE.with_borrow_mut(|state| {
                    if let Some(state) = state {
                        for folder in &folders {
                            state.wildcard(word, Some(folder));
                        }
                    }
                });
            }
        }
    }

    fn collect_repeated(
        &self,
        node: Node<'_>,
        words: &[&str],
        mut collect: impl FnMut(Option<&Path>),
    ) {
        if self.repeated.is_empty() {
            return;
        }
        let mut opaque = false;
        set_only_existing(true);
        let mut scope = Some(node);
        while let Some(current) = scope {
            if let Some(placement) = self.repeated.get(&current.id()) {
                opaque |= placement.opaque;
                for folder in &placement.absolute {
                    collect(Some(folder));
                }
            }
            scope = current.parent();
        }
        set_only_existing(false);
        if opaque && has_relative_argument_value(words) {
            mark_unplaced_relative();
        }
    }
}

pub(in crate::bash_permissions) fn mark_unplaced_relative() {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.unplaced_relative = true;
        }
    });
}

/// Collect one command's arguments in each folder the ordinary scan says it
/// may start in. A `None` base is a folder the scan lost; for it the
/// walker's placement of the command decides (see [`Placements::collect`]).
pub(super) fn collect_in_bases(
    bases: &[Option<&Path>],
    placements: &Placements<'_>,
    node: Node<'_>,
    words: &[&str],
    mut collect: impl FnMut(Option<&Path>),
) {
    placements.enter();
    for &base in bases.iter().filter(|base| base.is_some()) {
        collect(base);
    }
    if bases.contains(&None) {
        placements.collect(node, words, collect);
    } else {
        placements.collect_repeated(node, words, collect);
    }
}

fn set_only_existing(only_existing: bool) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.only_existing = only_existing;
        }
    });
}

pub(in crate::bash_permissions) fn collect_resolved_escape_path(path: PathBuf) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.push(path);
        }
    });
}

/// Collect the paths written inside `text` (see `written_paths`), resolved
/// against `cwd`. With `only_existing`, a path that does not exist adds
/// nothing: the caller only guesses that the command runs in `cwd`.
pub(in crate::bash_permissions) fn collect_written(
    text: &str,
    cwd: Option<&Path>,
    only_existing: bool,
) {
    if !active() {
        return;
    }
    let found = super::written_paths::written_path_targets(text, cwd);
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.written.extend(
                found
                    .into_iter()
                    .filter(|target| !only_existing || target.path.exists()),
            );
        }
    });
}

/// Keep a word or a part of the line whose working folder isn't certain (see
/// [`EscapeArgumentReport::unplaced_text`]).
pub(in crate::bash_permissions) fn collect_unplaced_text(text: &str) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.unplaced_text.push(text.to_owned());
        }
    });
}

pub(in crate::bash_permissions) fn collect_redirect(path: &Path, operation: AccessOperation) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.candidates.push(AccessGrant {
                path: path.to_owned(),
                operation,
                kind: GrantKind::File,
            });
        }
    });
}

/// A computed command name or an unsupported option can make the permission
/// scan unreadable without hiding the other argument words. Use only checked
/// word boundaries, and place each command's relative arguments as
/// [`Placements::collect`] describes.
pub(super) fn recover_unreadable_arguments<'tree>(
    placements: &Placements<'tree>,
    root: Node<'tree>,
    source: &str,
    commands: &[Node<'tree>],
    heredoc_args: &HeredocArgs<'tree>,
) {
    let functions = function_scope::definitions(root, source);
    let is_function = |head: &str| functions.iter().any(|(name, _)| *name == head);
    let head = |node: Node<'_>| {
        node.child_by_field_name("name")
            .and_then(|head| decode_literal_word(super::node_text(source, head)))
    };
    for &node in commands {
        if head(node)
            .is_some_and(|head| super::CWD_COMMANDS.contains(&head.as_str()) && !is_function(&head))
        {
            continue;
        }
        let Some(args) = redirect_args::arguments(node, source) else {
            continue;
        };
        let words: Vec<&str> = args
            .into_iter()
            .chain(heredoc_args.get(&node).into_iter().flatten().copied())
            .map(|arg| super::node_text(source, arg))
            .collect();
        placements.collect(node, &words, |cwd| collect(words.iter().copied(), cwd));
    }
}

/// A fresh child on each iteration does not accumulate the parent's changes.
/// Only count repetition inside the shell that actually performs the change.
fn repeating_shell<'tree>(
    root: Node<'tree>,
    mut node: Node<'tree>,
    child_shells: &std::collections::HashSet<usize>,
) -> Option<(Node<'tree>, bool)> {
    let mut in_loop = false;
    let mut in_function = false;
    while !child_shells.contains(&node.id()) {
        let Some(parent) = node.parent() else {
            return (in_loop || in_function).then_some((root, in_function));
        };
        in_loop |= super::super::tracked_cwd::is_loop(parent);
        in_function |= parent.kind() == "function_definition"
            && parent.child_by_field_name("body") == Some(node);
        node = parent;
    }
    (in_loop || in_function).then_some((node, in_function))
}

fn repeated_directory_change(node: Node<'_>, source: &str, head: &str) -> Option<RepeatedChange> {
    if !matches!(head, "cd" | "pushd" | "popd" | "command" | "builtin") {
        return None;
    }
    let parts = super::command_parts(source, node);
    let mut parts = parts.as_slice();
    let mut name = head.to_owned();
    while matches!(name.as_str(), "command" | "builtin") {
        parts = parts.get(1..)?;
        name = decode_literal_word(&parts.first()?.text)?;
    }
    let mut physical = false;
    let literal = match name.as_str() {
        "cd" => super::cd_words(parts).and_then(|words| {
            physical = super::cd_physical(&words);
            match super::cd_operands(&words) {
                [super::CdWord::Literal(word), ..] => Some(word.clone()),
                _ => None,
            }
        }),
        "pushd" => match parts.get(1..)? {
            [path] => decode_literal_word(&path.text)
                .filter(|word| super::pushd_directory_word(word, false)),
            [end, path] if decode_literal_word(&end.text).as_deref() == Some("--") => {
                decode_literal_word(&path.text)
                    .filter(|word| super::pushd_directory_word(word, true))
            }
            _ => None,
        },
        "popd" => None,
        _ => return None,
    };
    if literal.as_deref() == Some(".") {
        return None;
    }
    Some(
        literal
            .and_then(|word| super::cd_text_destination(&word, None, physical, &|_| false))
            // A per-process folder is not the same one here and in the shell.
            .filter(|path| super::resolve_physical(path).is_some())
            .map_or(RepeatedChange::Unfollowable, RepeatedChange::Absolute),
    )
}

/// Whether `change` can run before `command` in the shell that runs
/// `command`. A change inside a child shell (a subshell, a command or process
/// substitution, a pipeline stage including the last one, a job started with
/// `&`) moves only that child, so it counts only for commands inside the same
/// child. Then: it comes earlier on the line, or both sit in the same loop,
/// whose next pass runs `change` first. A command in a function body runs
/// wherever the function is called, so any change in its shell may come
/// first.
fn may_run_before(
    change: Node<'_>,
    command: Node<'_>,
    child_shells: &std::collections::HashSet<usize>,
) -> bool {
    let holds = |outer: Node<'_>| {
        outer.start_byte() <= command.start_byte() && command.end_byte() <= outer.end_byte()
    };
    // A function body can be called from any shell on the line, including a
    // child shell that also changes folder, so every change may run before it.
    if inside(command, &["function_definition"]) {
        return true;
    }
    let mut shell = Some(change);
    while let Some(node) = shell {
        if child_shells.contains(&node.id()) && !holds(node) {
            return false;
        }
        shell = node.parent();
    }
    if change.byte_range() != command.byte_range() && change.start_byte() <= command.start_byte() {
        return true;
    }
    let mut ancestor = change.parent();
    while let Some(node) = ancestor {
        if super::super::tracked_cwd::is_loop(node) && holds(node) {
            return true;
        }
        ancestor = node.parent();
    }
    false
}

fn inside(node: Node<'_>, kinds: &[&str]) -> bool {
    let mut ancestor = node.parent();
    while let Some(node) = ancestor.filter(|_| !super::scan_limit::expired()) {
        if kinds.contains(&node.kind()) {
            return true;
        }
        ancestor = node.parent();
    }
    false
}

/// Whether `node` may move the shell to a folder the directory walker cannot
/// follow, such as an alias definition, sourced code, a function call, or
/// a directory builtin with a computed destination.
fn changes_folder_unfollowably(
    node: Node<'_>,
    source: &str,
    cdpath: bool,
    is_function: &dyn Fn(&str) -> bool,
) -> bool {
    // A test (`[ … ]`) or other command without a name changes no folder. A
    // name built from an expansion may be `cd` or anything else; a name that
    // is merely not a plain word, such as `[`, is not computed.
    let Some(name) = node.child_by_field_name("name") else {
        return false;
    };
    let name = super::node_text(source, name);
    let Some(head) = decode_literal_word(name) else {
        return name.contains(['$', '`']);
    };
    if is_function(&head) {
        return true;
    }
    match head.as_str() {
        "source" | "." | "eval" | "alias" | "builtin" | "command" | "trap" | "enable" => true,
        "pushd" | "popd" if computed_stack_arguments(&head, node, source) => true,
        "cd" | "pushd" => {
            cdpath
                || redirect_args::arguments(node, source)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|arg| super::node_text(source, arg))
                    .find(|word| !word.starts_with('-') || *word == "-")
                    .is_some_and(|word| {
                        decode_literal_word(word).is_none_or(|word| word == "-")
                            && !word.starts_with('~')
                            && !word.starts_with("$HOME")
                            && !word.starts_with("\"$HOME")
                            && !word.starts_with("${HOME}")
                    })
        }
        _ => false,
    }
}

/// If the walk cannot resolve an expanded stack operand, the old folder is
/// not a useful guess: the operand might be a path, option or stack index.
fn computed_stack_arguments(head: &str, node: Node<'_>, source: &str) -> bool {
    matches!(head, "pushd" | "popd")
        && redirect_args::arguments(node, source).is_some_and(|args| {
            args.into_iter()
                .any(|arg| decode_literal_word(super::node_text(source, arg)).is_none())
        })
}

/// Whether any operand or extracted option value needs a working folder.
fn has_relative_argument_value(words: &[&str]) -> bool {
    let mut options = true;
    words.iter().any(|raw| {
        let Ok(Some(word)) = decode_escape_argument_word(raw) else {
            return false;
        };
        if options && word == "--" {
            options = false;
            return false;
        }
        let mut values = argument_values(&word, options);
        values.any(|value| {
            // A whole option is not an operand, but its attached values are.
            !(options && value == word && word.starts_with('-'))
                && !value.is_empty()
                && !remote_url(value)
                && file_scheme(value).is_none()
                && resolve_bash_path(value, None).is_none()
        })
    })
}

impl Capture {
    fn collect<'a>(
        &mut self,
        args: impl IntoIterator<Item = &'a str>,
        cwd: Option<&Path>,
        destination: Option<(usize, &str)>,
    ) {
        let mut options = true;
        for (index, arg) in args.into_iter().enumerate() {
            // Another expansion has no literal value; the card shows it.
            let Ok(Some(word)) = decode_escape_argument_word(arg) else {
                if let Some(word) = home_word(arg) {
                    self.written
                        .extend(super::written_paths::written_path_targets(&word, cwd));
                }
                self.wildcard(arg, cwd);
                continue;
            };
            let only_existing = self.only_existing;
            self.written.extend(
                super::written_paths::written_path_targets(&word, cwd)
                    .into_iter()
                    .filter(|target| !only_existing || target.path.exists()),
            );
            if options && word == "--" {
                options = false;
                continue;
            }
            if word.is_empty() || (options && word == "-") {
                continue;
            }
            for value in argument_values(&word, options) {
                let destination = destination == Some((index, value));
                self.path(value, cwd, destination);
            }
        }
    }

    /// Collect the files that a word with a wildcard names now.
    fn wildcard(&mut self, word: &str, cwd: Option<&Path>) {
        #[cfg(unix)]
        for path in super::expanded_line::possible_paths(word, cwd, &self.values) {
            self.path(&path, cwd, false);
        }
        #[cfg(not(unix))]
        let _ = (word, cwd);
    }

    fn path(&mut self, text: &str, cwd: Option<&Path>, destination: bool) {
        // A guessed option-value split can land inside an ordinary value, as
        // `file:` does in `-eprofile:`; a value that does not decode to one
        // local path contributes nothing from its URL reading.
        match file_url_path(text) {
            Ok(None) => return self.literal_path(text, cwd, destination),
            Ok(Some(path)) => {
                if let Some(path) = resolve_bash_path(&path, cwd) {
                    self.push(path);
                }
            }
            Err(()) => {}
        }
        // A program that does not parse URLs reads the same word as an
        // ordinary relative filename: when `file:` is a folder or a link to
        // one, `head file:/key` opens `key` inside it. Check that reading too.
        // Windows cannot name such a folder, because a colon after a file
        // name selects one of that file's data streams.
        if !cfg!(windows) {
            self.literal_path(text, cwd, destination);
        }
    }

    /// Collect `text` read as a path, not as a URL.
    fn literal_path(&mut self, text: &str, cwd: Option<&Path>, destination: bool) {
        if destination || text.is_empty() || super::is_device_file(text) {
            return;
        }
        // A program that does not parse URLs opens a network URL as an
        // ordinary relative filename: when `https:` is a folder or a link to
        // one, `head https://key` opens `key` inside it. The network reading
        // names no local file, so only this reading needs the check. Windows
        // cannot name such a folder, because a colon after a file name
        // selects one of that file's data streams.
        if cfg!(windows) && remote_url(text) {
            return;
        }
        if let Some(path) = resolve_bash_path(text, cwd) {
            self.push(path);
        }
    }

    fn push(&mut self, path: PathBuf) {
        if self.only_existing && !path.exists() {
            return;
        }
        let path = expand_short_names(path);
        let kind = if path.is_dir() {
            GrantKind::Subtree
        } else {
            GrantKind::File
        };
        self.candidates.push(AccessGrant {
            path,
            operation: AccessOperation::Read,
            kind,
        });
    }
}

/// A word in the home folder as the shell reads it, starting with `~/`:
/// `~/.s'sh/k'ey` and `"$HOME"/.ssh/key` both spell one path, but neither
/// stands whole in the raw text. `None` when another part of it expands.
fn home_word(raw: &str) -> Option<String> {
    // Each spelling, and the quote that goes on after it.
    [
        ("~", ""),
        ("$HOME", ""),
        ("${HOME}", ""),
        ("\"$HOME\"", ""),
        ("\"${HOME}\"", ""),
        ("\"$HOME", "\""),
        ("\"${HOME}", "\""),
    ]
    .into_iter()
    .find_map(|(home, quote)| {
        let rest = raw.strip_prefix(home)?;
        rest.starts_with('/')
            .then(|| decode_literal_word(&format!("{quote}{rest}")))?
            .map(|rest| format!("~{rest}"))
    })
}

/// Expand Windows short (8.3) filenames before the protected-path check.
pub(super) fn expand_short_names(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    let path = aft_base::policy_path::canonicalize_lenient(&path).unwrap_or(path);
    path
}

/// The word itself and the values an option may carry inside it, including
/// guessed splits after a short option.
fn argument_values(word: &str, options: bool) -> impl Iterator<Item = &str> {
    let may_attach = options || !word.starts_with('-');
    // Include assignment-style operands such as `if=FILE`.
    let assignment = word
        .split_once('=')
        .filter(|(key, _)| may_attach && option_key(key))
        .map(|(_, value)| value);
    let values = [
        Some(word),
        word.strip_prefix('@'),
        assignment,
        assignment.and_then(|value| value.strip_prefix('@')),
    ];
    values.into_iter().flatten().chain(
        short_option_value_offsets(word)
            .filter(move |_| may_attach)
            .map(|at| &word[at..]),
    )
}

pub(super) fn resolve_bash_path(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = join_bash_path(text, cwd)?;
    super::resolve_physical_using(&path, |path| {
        // A filesystem error leaves the target unknown, not a lexical guess.
        super::super::path_resolution::resolve(path, false)
    })
}

pub(super) fn join_bash_path(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let mapped;
    let text = match msys_path::to_native(text) {
        msys_path::Native::Same => text,
        msys_path::Native::Mapped(native) => {
            mapped = native;
            &mapped
        }
        msys_path::Native::Unknown => return None,
    };
    if super::drive_relative(text) {
        return None;
    }
    let path = super::joined_path(text, cwd)?;
    (!msys_path::leaves_root(&path)).then_some(path)
}

/// A single dash does not tell us where an option name ends, so consider each
/// character boundary after its first character as a possible value start.
pub(in crate::bash_permissions) fn short_option_value_offsets(
    word: &str,
) -> impl Iterator<Item = usize> + '_ {
    word.strip_prefix('-')
        .filter(|short| !short.starts_with('-'))
        .unwrap_or_default()
        .char_indices()
        .skip(1)
        .map(|(at, _)| at + 1)
}

pub(in crate::bash_permissions) fn option_key(key: &str) -> bool {
    let name = key
        .strip_prefix("--")
        .or_else(|| key.strip_prefix('-'))
        .unwrap_or(key);
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(in crate::bash_permissions) fn file_scheme(text: &str) -> Option<&str> {
    let (scheme, rest) = text.trim().split_once(':')?;
    scheme.eq_ignore_ascii_case("file").then_some(rest)
}

/// `Ok(None)` is not a file URL. A file URL must name one unambiguous absolute
/// local path before the escape collector can apply its usual read checks.
pub(in crate::bash_permissions) fn file_url_path(text: &str) -> Result<Option<String>, ()> {
    let Some(rest) = file_scheme(text) else {
        return Ok(None);
    };
    if text != text.trim() {
        return Err(());
    }
    let path = if let Some(authority_and_path) = rest.strip_prefix("//") {
        let slash = authority_and_path.find('/').ok_or(())?;
        let (host, path) = authority_and_path.split_at(slash);
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return Err(());
        }
        path
    } else {
        rest
    };
    // Queries, fragments, and curl's URL glob syntax do not name a single
    // literal path. The shared decoder tolerates malformed escapes, so check
    // each escape before decoding.
    if !path.starts_with('/')
        || path.contains(['?', '#', '[', ']', '{', '}'])
        || path.match_indices('%').any(|(i, _)| {
            !path
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        })
    {
        return Err(());
    }
    let decoded = aft_base::percent_decode::percent_decode(path).ok_or(())?;
    // URL parsers can collapse `..` before the filesystem follows symlinks.
    // Extra leading separators or backslashes can change the host or root.
    if decoded.starts_with("//")
        || decoded.contains('\\')
        || decoded.contains(char::is_control)
        || decoded.split('/').any(|part| part == "..")
    {
        return Err(());
    }
    #[cfg(windows)]
    let decoded = {
        let path = &decoded[1..];
        // A rooted path without a drive depends on the active drive. Accept
        // only a drive-qualified file URI, not a network share or device stream.
        let [drive, b':', b'/', ..] = path.as_bytes() else {
            return Err(());
        };
        if !drive.is_ascii_alphabetic()
            || path[3..].contains([':', '"', '<', '>', '|', '*', '?'])
            || path[3..].split('/').any(|part| part.ends_with(['.', ' ']))
        {
            return Err(());
        }
        path.to_owned()
    };
    Ok(Some(decoded))
}

pub(in crate::bash_permissions) fn remote_url(text: &str) -> bool {
    // Exempt only network protocols, never local file URLs or an arbitrary
    // string containing a colon, which can still be an ordinary filename.
    text.split_once("://").is_some_and(|(scheme, authority)| {
        !authority.is_empty()
            && ["http", "https", "ftp", "ssh", "git", "sftp"]
                .iter()
                .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

#[cfg(test)]
mod readability_tests {
    use super::*;

    #[test]
    fn escape_file_urls_decode_only_unambiguous_absolute_paths() {
        let url_root = if cfg!(windows) {
            "/C:/project"
        } else {
            "/project"
        };
        let native_root = if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        };
        let expected = format!("{native_root}/some file+%20.txt");
        for prefix in ["file:", "file://", "FILE://LocalHost"] {
            let url = format!("{prefix}{url_root}/some%20file+%2520.txt");
            assert_eq!(file_url_path(&url), Ok(Some(expected.clone())), "{url}");
        }
        for url in [
            "file://".into(),
            "file://localhost".into(),
            "file:relative.txt".into(),
            format!("file://not-local{url_root}/key"),
            format!("file://{url_root}/key%"),
            format!("file://{url_root}/key%2x"),
            format!("file://{url_root}/key%ff"),
            format!("file://{url_root}/key%00"),
            format!("file://{url_root}/key%5Cpath"),
            format!("file://{url_root}/%2e%2e/key"),
            format!("file://{url_root}/key?query"),
            format!("file://{url_root}/key#fragment"),
            format!("file://{url_root}/key[1-2]"),
            format!(" file://{url_root}/key"),
        ] {
            assert_eq!(file_url_path(&url), Err(()), "{url}");
        }
        for url in [
            "http://example.invalid/path",
            "https://example.invalid/path",
            "git://example.invalid/path",
        ] {
            assert_eq!(file_url_path(url), Ok(None), "{url}");
            assert!(remote_url(url), "{url}");
        }
    }

    #[test]
    fn bash_escape_keeps_paths_written_inside_decoded_words_apart() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let key = root.join("private/key");
        // The quotes split the path in the raw text; only the decoded word
        // spells it whole.
        let command = format!(r#"python3 -c 'open("{}/pri'"vate/key\")""#, root.display());
        let (_, targets, written) = capture_escape_argument_check(|| {
            scan_with_syntax(&command, &root, &root, None, ShellSyntax::Bash)
        });
        assert!(
            written
                .iter()
                .any(|target| target.path == key && target.kind == GrantKind::File),
            "{command}: {written:?}"
        );
        assert!(
            !targets.iter().any(|target| target.path == key),
            "{command}: {targets:?}"
        );
    }

    #[test]
    fn bash_escape_checks_literal_argv_alongside_visible_expansions() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let protected = root.join("HEAD~1");
        for word in [
            "$DEST",
            r#""$file/probe""#,
            "$(true)",
            "`true`",
            "fixture*.txt",
        ] {
            let command = format!("head {word} HEAD~1");
            let (_, targets) = capture_escape_argument_targets(|| {
                scan_with_syntax(&command, &root, &root, None, ShellSyntax::Bash)
            });
            assert!(
                targets.iter().any(|target| target.path == protected),
                "{command}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_escape_checks_env_delegate_without_waiving_shell_permission() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let command = "env JAVA_HOME=jdk /bin/sh -c 'head local.txt'";
        let scan = || scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash);
        let ordinary = scan();
        let (asks, targets) = capture_escape_argument_targets(scan);
        assert!(ordinary.iter().any(|ask| ask.unreadable));
        assert_eq!(
            serde_json::to_value(&asks).unwrap(),
            serde_json::to_value(&ordinary).unwrap()
        );
        assert!(targets
            .iter()
            .any(|target| target.path == root.join("local.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn bash_escape_checks_git_log_literals_without_waiving_shell_permission() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        for (command, path) in [
            ("git log @{u}..HEAD", "@{u}..HEAD"),
            ("git log -L10,20:src/main.c", "src/main.c"),
        ] {
            let (asks, targets) = capture_escape_argument_targets(|| {
                scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash)
            });
            assert!(asks.iter().any(|ask| ask.unreadable), "{command}");
            assert!(
                targets.iter().any(|target| target.path == root.join(path)),
                "{command}"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn bash_escape_ignores_failed_file_url_guesses_inside_short_options() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        std::fs::write(root.join("README.md"), "fixture").unwrap();
        let scan = |command: &str| {
            capture_escape_argument_targets(|| {
                scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash)
            })
            .1
        };
        // `-eprofile:` passes the pattern `profile:`; the guessed split at
        // `file:` is not a file URL the program reads.
        let targets = scan("rg -eprofile: README.md");
        assert!(targets
            .iter()
            .any(|target| target.path == root.join("README.md")));
        // A guessed split that decodes to a local path is still checked.
        let command = format!("rg -efile://{}/private/key x", root.display());
        let targets = scan(&command);
        assert!(
            targets
                .iter()
                .any(|target| target.path == root.join("private/key")),
            "{command}: {targets:?}"
        );
    }

    #[test]
    fn bash_escape_checks_a_file_url_word_also_as_a_relative_filename() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        // `head` opens `file:/key` as `key` inside the folder `file:`, which
        // here links to `private`; `curl` reads the same word as `/key`.
        std::os::unix::fs::symlink("private", root.join("file:")).unwrap();
        for command in ["head file:/key", "head file:///key", "head -- file:/key"] {
            let (_, targets) = capture_escape_argument_targets(|| {
                scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash)
            });
            for expected in [Path::new("/key"), &root.join("private/key")] {
                assert!(
                    targets.iter().any(|target| target.path == expected),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }

    #[test]
    fn bash_escape_checks_a_network_url_word_also_as_a_relative_filename() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        // `head` opens `https://key` as `key` inside the folder `https:`;
        // `curl` reads the same word from the network. The folder here is a
        // link to `private` for some schemes and a plain folder for others.
        for (scheme, linked) in [
            ("http", true),
            ("https", true),
            ("ftp", true),
            ("ssh", false),
            ("git", false),
            ("sftp", false),
        ] {
            let folder = root.join(format!("{scheme}:"));
            let expected = if linked {
                std::os::unix::fs::symlink("private", &folder).unwrap();
                root.join("private/key")
            } else {
                std::fs::create_dir(&folder).unwrap();
                std::fs::write(folder.join("key"), "fixture").unwrap();
                folder.join("key")
            };
            for command in [
                format!("head {scheme}://key"),
                format!("head -- {scheme}://key"),
                format!("head --file={scheme}://key"),
            ] {
                let (_, targets) = capture_escape_argument_targets(|| {
                    scan_with_syntax(&command, &root, &root, None, ShellSyntax::Bash)
                });
                assert!(
                    targets.iter().any(|target| target.path == expected),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }

    #[test]
    fn proven_copy_landing_limits_only_the_modeled_destination() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let assets = root.join("assets");
        let container = root.join("container");
        std::fs::create_dir(&assets).unwrap();
        std::fs::create_dir(&container).unwrap();
        let targets = |command| {
            capture_escape_argument_targets(|| {
                super::super::scan_with_project_root(command, &root, &root)
            })
            .1
        };
        for command in [
            "cp -r assets container",
            "cp -r --target-directory=container assets",
            "rsync -r assets container",
            "scp -r assets container",
        ] {
            let grants = targets(command);
            for (path, operation, kind) in [
                (assets.clone(), AccessOperation::Read, GrantKind::Subtree),
                (container.clone(), AccessOperation::Write, GrantKind::File),
                (
                    container.join("assets"),
                    AccessOperation::Write,
                    GrantKind::Subtree,
                ),
            ] {
                assert!(
                    grants.contains(&AccessGrant {
                        path,
                        operation,
                        kind
                    }),
                    "{command}: {grants:?}"
                );
            }
            assert!(
                !grants.contains(&AccessGrant {
                    path: container.clone(),
                    operation: AccessOperation::Read,
                    kind: GrantKind::Subtree,
                }),
                "{command}: {grants:?}"
            );
        }
        // The same word used as a source or by another program stays a read.
        for command in ["cp -r container container", "./cp -r assets container"] {
            assert!(
                targets(command).contains(&AccessGrant {
                    path: container.clone(),
                    operation: AccessOperation::Read,
                    kind: GrantKind::Subtree,
                }),
                "{command}"
            );
        }
    }
}

#[cfg(test)]
#[path = "escape_folder_changes_tests.rs"]
mod folder_changes;
