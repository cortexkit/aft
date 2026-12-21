//! The folders a PowerShell line may be in when each of its commands runs,
//! for the protected-path check before a one-time run outside the sandbox.
//!
//! A literal location change (`Set-Location`, `cd`, `sl`, `chdir`,
//! `Push-Location`, `pushd`, `cd..`) is followed in order, so a later relative
//! argument resolves in the folder it names. A change can fail, and the
//! scanner flattens nested commands, so the folder before a change stays
//! possible. After a change the reader cannot resolve (a variable, an
//! expression, `Pop-Location`), the line may be anywhere; the folders before
//! it, the starting folder and the project root stay possible. A possible
//! folder that is not the followed one contributes only paths that exist
//! there.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use super::{heads, paths, policy, Clause, Scan, ScannedCommand};

#[derive(Default)]
pub(super) enum ScopeKind {
    #[default]
    Root,
    Deferred(Option<String>),
    Child {
        unknown_start: bool,
    },
}

#[derive(Default)]
pub(super) struct Scope {
    pub(super) parent: usize,
    pub(super) kind: ScopeKind,
    pub(super) first_opaque: Option<usize>,
}

impl Scope {
    pub(super) fn note_effect(&mut self, at: usize) {
        earliest(&mut self.first_opaque, at);
    }
}

fn earliest(position: &mut Option<usize>, at: usize) {
    *position = Some(position.map_or(at, |prior| prior.min(at)));
}

/// Braces in control flow run in the current scope. A script block is code
/// that can be called later unless it is the literal head of `&` or `.`.
pub(super) fn scope_kind(
    clause: Clause,
    invocation: bool,
    words: &[Vec<u16>],
) -> Option<ScopeKind> {
    let head = || words.first().map(|head| String::from_utf16_lossy(head));
    match clause {
        Clause::Deferred => Some(ScopeKind::Deferred(head().map(|name| function_name(&name)))),
        Clause::Class => Some(ScopeKind::Deferred(None)),
        Clause::None | Clause::Member if !(invocation && words.is_empty()) => {
            let child = head().and_then(|head| {
                let canonical = heads::canonical(&head, true);
                match policy::program(canonical).as_str() {
                    "powershell" | "pwsh" => Some(false),
                    "start-job" | "start-threadjob" => Some(true),
                    _ => None,
                }
            });
            Some(child.map_or(ScopeKind::Deferred(None), |unknown_start| {
                ScopeKind::Child { unknown_start }
            }))
        }
        _ => None,
    }
}

fn function_name(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_ascii_lowercase()
}

/// A separate set of locations for each runspace, gathered in source order
/// using the same folder walker as immediate commands. Deferred bodies do not
/// move the walker where they are defined; their callers may run anywhere the
/// walker reached, including a folder it lost track of.
pub(super) fn walk(
    scan: &Scan,
    start: PathBuf,
    project_root: Option<PathBuf>,
    legacy: bool,
    mut visit: impl FnMut(&ScannedCommand, &str, &Folders),
) {
    let mut effects = Vec::with_capacity(scan.commands.len());
    let mut same_runspace = vec![0; scan.scopes.len()];
    let mut deferred = vec![false; scan.scopes.len()];
    let mut names = HashSet::new();
    let mut deferred_changes = vec![false; scan.scopes.len()];
    for (index, scope) in scan.scopes.iter().enumerate().skip(1) {
        same_runspace[index] = match scope.kind {
            ScopeKind::Child { .. } => index,
            _ => same_runspace[scope.parent],
        };
        if let ScopeKind::Deferred(name) = &scope.kind {
            deferred[index] = true;
            deferred_changes[same_runspace[index]] |= scope.first_opaque.is_some();
            names.extend(
                name.as_ref()
                    .map(|name| (same_runspace[index], name.clone())),
            );
        }
    }
    for command in &scan.commands {
        let scope = command.escape_scope;
        let head = String::from_utf16_lossy(&command.words[0]);
        let invokes_function = names.contains(&(same_runspace[scope], function_name(&head)));
        let change = location_change(command, &head, legacy);
        // A body that calls another function can also change the location.
        if deferred[scope] && (change.is_some() || invokes_function) {
            deferred_changes[same_runspace[scope]] = true;
        }
        effects.push((head, change, invokes_function));
    }

    // Applying a change after visiting its arguments is enough for ordinary
    // command lists. The source position handles effects in an enclosing
    // command's arguments, which the lexer lists after the enclosing command.
    let mut first_opaque: Vec<_> = scan.scopes.iter().map(|scope| scope.first_opaque).collect();
    for (command, (head, change, invokes_function)) in scan.commands.iter().zip(&mut effects) {
        let scope = command.escape_scope;
        let runs_block =
            !is_child(head, legacy) && command.raw_words.iter().any(|raw| policy::is_block(raw));
        if deferred_changes[same_runspace[scope]] && (*invokes_function || runs_block) {
            *change = Some(None);
        }
        if matches!(change, Some(None)) {
            // A change can precede itself on another pass of a loop, but its
            // own arguments normally run before its location effect.
            let at = command.repeat_from.unwrap_or(command.source_end + 1);
            earliest(&mut first_opaque[scope], at);
        }
    }

    let mut live: Vec<Option<Folders>> = vec![None; scan.scopes.len()];
    let mut reached: Vec<Reached> = (0..scan.scopes.len()).map(|_| Reached::default()).collect();
    let mut visited = vec![false; scan.commands.len()];
    let root = Folders::new(start, project_root);
    live[0] = Some(root.clone());
    for place_deferred in [false, true] {
        for (index, (command, (head, change, _))) in scan.commands.iter().zip(&effects).enumerate()
        {
            if visited[index] {
                continue;
            }
            let scope = command.escape_scope;
            if !activate(scope, place_deferred, scan, &mut live, &reached, &root) {
                continue;
            }
            let folders = live[scope].as_mut().unwrap();
            if first_opaque[scope].is_some_and(|at| at <= command.source_end)
                && folders.exact().is_some()
            {
                folders.change(None);
            }
            if !place_deferred {
                reached[scope].record(folders);
            }
            visit(command, head, folders);
            visited[index] = true;
            if let Some(target) = change {
                folders.change(target.as_ref());
            }
        }
        if !place_deferred {
            // A last change in a loop or callback can precede a later call.
            for ((reached, folders), opaque) in reached.iter_mut().zip(&mut live).zip(&first_opaque)
            {
                if let Some(folders) = folders {
                    // A deferred call may happen after a lexical effect not
                    // followed by another command in the flattened list.
                    if opaque.is_some() && folders.exact().is_some() {
                        folders.change(None);
                    }
                    reached.record(folders);
                }
            }
        }
    }
}

fn activate(
    index: usize,
    place_deferred: bool,
    scan: &Scan,
    live: &mut [Option<Folders>],
    reached: &[Reached],
    root: &Folders,
) -> bool {
    if live[index].is_some() {
        return true;
    }
    let scope = &scan.scopes[index];
    let folders = match scope.kind {
        ScopeKind::Deferred(_) if place_deferred => {
            let mut caller = scope.parent;
            while matches!(scan.scopes[caller].kind, ScopeKind::Deferred(_)) {
                caller = scan.scopes[caller].parent;
            }
            if reached[caller].known.is_empty() {
                // A child launched from a deferred body was not walked in
                // the first pass, so its possible call folders are incomplete.
                activate(caller, place_deferred, scan, live, reached, root);
                let mut folders = live[caller].as_ref().unwrap_or(root).clone();
                folders.change(None);
                folders
            } else {
                reached[caller].as_folders(root)
            }
        }
        ScopeKind::Child { unknown_start }
            if activate(scope.parent, place_deferred, scan, live, reached, root) =>
        {
            let mut folders = live[scope.parent].as_ref().unwrap().clone();
            if unknown_start {
                folders.change(None);
            }
            folders
        }
        _ => return false,
    };
    live[index] = Some(folders);
    true
}

#[derive(Default)]
struct Reached {
    known: BTreeSet<PathBuf>,
    first: Option<PathBuf>,
    unknown: bool,
}

impl Reached {
    fn record(&mut self, folders: &Folders) {
        self.unknown |= folders.exact.is_none();
        if self.first.is_none() {
            self.first.clone_from(&folders.exact);
        }
        self.known.extend(folders.guesses.iter().cloned());
        self.known.extend(folders.exact.iter().cloned());
    }

    fn as_folders(&self, root: &Folders) -> Folders {
        let mut folders = root.clone();
        folders.exact = if self.unknown {
            None
        } else {
            self.first.clone()
        };
        folders.guesses = self
            .known
            .iter()
            .filter(|guess| Some(*guess) != folders.exact.as_ref())
            .cloned()
            .collect();
        folders
    }
}

/// The folder a literal location change names.
pub(super) struct Target {
    raw: String,
    word: String,
    literal: bool,
}

impl Target {
    fn resolve(&self, from: &Path) -> Option<PathBuf> {
        paths::resolve(&self.raw, &self.word, self.literal, Some(from))
    }
}

#[derive(Clone)]
pub(super) struct Folders {
    /// The folder the line is in when every change so far was followed.
    exact: Option<PathBuf>,
    /// Other existing folders the line may be in.
    guesses: Vec<PathBuf>,
    start: PathBuf,
    project_root: Option<PathBuf>,
}

impl Folders {
    pub(super) fn new(start: PathBuf, project_root: Option<PathBuf>) -> Self {
        Self {
            exact: Some(start.clone()),
            guesses: Vec::new(),
            start,
            project_root,
        }
    }

    pub(super) fn exact(&self) -> Option<&Path> {
        self.exact.as_deref()
    }

    pub(super) fn guesses(&self) -> impl Iterator<Item = &Path> {
        self.guesses.iter().map(PathBuf::as_path)
    }

    /// Apply a location change: `Some` for a literal folder, `None` for one
    /// the reader cannot resolve.
    fn change(&mut self, target: Option<&Target>) {
        let before = self.exact.take();
        let mut guesses = match target {
            Some(target) => {
                self.exact = before.as_deref().and_then(|from| target.resolve(from));
                let mut guesses: Vec<_> = self
                    .guesses
                    .iter()
                    .filter_map(|from| target.resolve(from))
                    .collect();
                guesses.append(&mut self.guesses);
                guesses
            }
            None => {
                let mut guesses = std::mem::take(&mut self.guesses);
                guesses.push(self.start.clone());
                guesses.extend(self.project_root.clone());
                guesses
            }
        };
        // The change may fail or run only on one branch, so the folder before
        // it stays possible.
        guesses.extend(before);
        guesses.retain(|folder| folder.is_dir() && Some(folder) != self.exact.as_ref());
        guesses.sort();
        guesses.dedup();
        self.guesses = guesses;
    }
}

/// `None` when `command` does not change location; `Some(None)` when it
/// does, to a folder the reader cannot resolve.
pub(super) fn location_change(
    command: &ScannedCommand,
    head: &str,
    legacy: bool,
) -> Option<Option<Target>> {
    if command.method {
        return Some(None);
    }
    let raw = &command.raw_words[0];
    let canonical = heads::canonical(head, legacy);
    let program = policy::program(canonical);
    if script_file(head)
        || matches!(
            program.as_str(),
            "invoke-expression" | "set-alias" | "new-alias"
        )
        || (program == "invoke-command"
            && !command.raw_words.iter().any(|raw| policy::is_block(raw)))
        || !policy::is_static_word(raw) && !policy::is_block(raw)
    {
        return Some(None);
    }
    if paths::location_function(head) {
        return Some(head.eq_ignore_ascii_case("cd..").then(|| Target {
            raw: "..".into(),
            word: "..".into(),
            literal: true,
        }));
    }
    let model = if heads::bare(head) { canonical } else { head };
    if !paths::changes_directory(model) {
        // A module-qualified cmdlet does not follow the bare-name binding
        // model, but it can still change location when its module is loaded.
        if heads::module_qualified(head) && paths::changes_directory(canonical) {
            return Some(None);
        }
        return None;
    }
    let follows = canonical.eq_ignore_ascii_case("set-location")
        || canonical.eq_ignore_ascii_case("push-location");
    if !follows || !policy::is_static_word(&command.raw_words[0]) {
        return Some(None);
    }
    Some(literal_target(command))
}

fn is_child(head: &str, legacy: bool) -> bool {
    matches!(
        policy::program(heads::canonical(head, legacy)).as_str(),
        "powershell" | "pwsh" | "start-job" | "start-threadjob"
    )
}

pub(super) fn script_file(head: &str) -> bool {
    Path::new(head)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"))
}

/// The one literal folder operand, positional or as `-Path`/`-LiteralPath`.
/// Any other parameter, a computed word, or the history entries `+` and `-`
/// leave the folder unknown.
fn literal_target(command: &ScannedCommand) -> Option<Target> {
    let mut found: Option<Target> = None;
    let mut pending: Option<bool> = None;
    let mut set = |target: Target| found.replace(target).is_none().then_some(());
    for (raw, word) in command.raw_words.iter().zip(&command.words).skip(1) {
        let word = String::from_utf16(word).ok()?;
        if !policy::is_static_word(raw) {
            return None;
        }
        if let Some(literal) = pending.take() {
            set(Target {
                raw: raw.clone(),
                word,
                literal,
            })?;
            continue;
        }
        if raw.starts_with('-') && word.starts_with('-') {
            let (name, value) = match word.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (word.as_str(), None),
            };
            let literal = if name.eq_ignore_ascii_case("-Path") {
                false
            } else if name.eq_ignore_ascii_case("-LiteralPath") {
                true
            } else if name.eq_ignore_ascii_case("-PassThru") && value.is_none() {
                continue;
            } else {
                return None;
            };
            match value {
                Some(value) => set(Target {
                    raw: raw.split_once(':')?.1.to_owned(),
                    word: value.to_owned(),
                    literal,
                })?,
                None => pending = Some(literal),
            }
            continue;
        }
        set(Target {
            raw: raw.clone(),
            word,
            literal: false,
        })?;
    }
    if pending.is_some() {
        return None;
    }
    found.filter(|target| target.word != "+" && target.word != "-")
}
