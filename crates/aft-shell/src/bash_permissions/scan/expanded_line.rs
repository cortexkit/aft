//! The line of a command outside the sandbox, written out the way bash runs
//! it now, for the check before its card.
//!
//! The checks of the copy programs and of most others need every word's exact
//! text: a word with a wildcard, braces or `~/` may be an option or name a
//! tree they can't place, so they refuse it. But what bash makes of such a
//! word is known when nothing earlier in the line can change it. Here those
//! words are replaced by what bash makes of them, `for` loops over such words
//! by one copy of their body for each turn, and `find … -exec` by one command
//! for each file found. Then the usual checks read the new line, so every
//! match is compared with the protected files like a path written in full.
//!
//! The new line only ever stands for the same commands. Wherever that isn't
//! certain, the word, loop or `find` stays as written and keeps its question.
//! The line that runs is always the one the agent wrote.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use tree_sitter::Node;

use super::super::{indirect::quote, redirect_args};
use super::{collect_commands, home_words, node_text, parse_tree, resolve_on_disk, ShellSyntax};
use super::{PermissionAsk, PermissionKind};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;

mod braces;
#[cfg(test)]
mod line_tests;
mod possible;
mod values;
mod words;
pub(super) use values::Values;
use words::{Budget, Found, Match, Pattern, Reading, Setting};

/// Rounds of replacement, each of which may bring up words inside a loop.
const MAX_ROUNDS: usize = 32;
/// Commands and bytes in the written-out line.
const MAX_COMMANDS: usize = 400;
const MAX_BYTES: usize = 512 * 1024;

/// Settings of the shell that change what a wildcard matches, if AFT itself
/// was started with them. A call can't set them.
const SHELL_SETTINGS: &[&str] = &["GLOBIGNORE", "SHELLOPTS", "BASHOPTS", "BASH_COMPAT"];

/// Syntax a written-out line may hold beyond that of `home_words`. None of it
/// can give a variable a value, apart from the variable of a `for` loop.
const MORE_SYNTAX: &[&str] = &[
    "brace_expression",
    "compound_statement",
    "do_group",
    "elif_clause",
    "else_clause",
    "expansion",
    "for_statement",
    "if_statement",
    "subshell",
];

/// Scan `command` written out, with `scan`. `None` when nothing in it needs
/// that, or when the scan isn't the one before a card.
pub(super) fn scan(
    command: &str,
    cwd: &Path,
    syntax: ShellSyntax,
    cdpath: bool,
    scan: &dyn Fn(&str) -> Vec<PermissionAsk>,
) -> Option<Vec<PermissionAsk>> {
    // A saved program runs without a card, so it keeps its narrower rules.
    if !super::capturing_omitted_targets() || super::list_arguments::active() {
        return None;
    }
    record_possible(command, cwd);
    let (line, matched) = match written_out(command, cwd, syntax, cdpath) {
        Ok(line) => line?,
        Err(TooDeep) => return Some(vec![super::parse_failed_ask(true)]),
    };
    // The commands as typed, for the rules that name them. What this scan
    // found out about paths is replaced by the scan of the new line.
    let (typed, _) = super::capture_omitted_targets(|| scan(command));
    let mut asks = scan(&line);
    super::record_matched(matched);
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    asks.extend(
        typed
            .into_iter()
            .filter(|ask| ask.kind == PermissionKind::Bash)
            .filter(|ask| !ask.unreadable && ask.reason.is_none()),
    );
    for ask in asks {
        super::push_ask(&mut merged, &mut seen, ask);
    }
    Some(merged)
}

/// A word holds more braces than the scan reads.
#[derive(Debug, PartialEq, Eq)]
struct TooDeep;

/// The new line, and the places of the names its wildcards matched. `None`
/// when nothing in `command` needs writing out.
fn written_out(
    command: &str,
    cwd: &Path,
    syntax: ShellSyntax,
    cdpath: bool,
) -> Result<Option<(String, Vec<PathBuf>)>, TooDeep> {
    if !matches!(syntax, ShellSyntax::Bash | ShellSyntax::Posix)
        || !(command.contains(['*', '?', '[', '{', '~', '$']))
        || SHELL_SETTINGS
            .iter()
            .any(|name| std::env::var_os(name).is_some())
    {
        return Ok(None);
    }
    let home = std::env::var("HOME").ok();
    let mut writer = Writer {
        start: cwd,
        pwd: cwd.to_str(),
        home: home
            .as_deref()
            .map(|home| home.trim_end_matches('/'))
            .filter(|home| home.starts_with('/')),
        braces: syntax == ShellSyntax::Bash,
        cdpath,
        budget: Budget::new(),
        matched: Vec::new(),
    };
    let mut line = command.to_owned();
    for _ in 0..MAX_ROUNDS {
        let next = writer.round(&line);
        if writer.budget.too_deep {
            return Err(TooDeep);
        }
        let Some(next) = next else {
            break;
        };
        if next.len() > MAX_BYTES {
            return Ok(None);
        }
        line = next;
    }
    Ok((line != command).then_some((line, writer.matched)))
}

/// The paths that `raw`, a word with a wildcard or braces, may stand for.
pub(super) fn possible_paths(raw: &str, cwd: Option<&Path>, values: &Values) -> Vec<String> {
    if !raw.contains(['*', '?', '[', '{']) {
        return Vec::new();
    }
    let readings = values.readings(raw);
    let paths = readings
        .iter()
        .flat_map(|known| possible::paths(raw, cwd, known));
    let mut paths: Vec<_> = paths.collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// Record the files that the words of known commands may name when a part of a
/// word isn't known, for the comparison with the protected files.
fn record_possible(command: &str, cwd: &Path) {
    if !command.contains(['*', '?', '[', '{']) || !command.contains(['$', '`']) {
        return;
    }
    let Some(tree) = parse_tree(command) else {
        return;
    };
    let mut commands = Vec::new();
    collect_commands(tree.root_node(), &mut commands);
    let values = Values::of(tree.root_node(), command);
    for node in commands {
        let known = node
            .child_by_field_name("name")
            .and_then(|name| decode_literal_word(node_text(command, name)))
            .is_some_and(|head| Program::named(&head).is_some());
        let words = redirect_args::arguments(node, command).filter(|_| known);
        for word in words.unwrap_or_default() {
            let raw = node_text(command, word);
            // The values of `$HOME` and `$PWD` are known.
            let spelled = raw.replace("$HOME", "").replace("$PWD", "");
            if !spelled.contains(['$', '`']) {
                continue;
            }
            for path in possible_paths(raw, Some(cwd), &values) {
                let path = resolve_on_disk(&cwd.join(path));
                let kind = if path.is_dir() {
                    GrantKind::Subtree
                } else {
                    GrantKind::File
                };
                super::record_omitted_target(&path, AccessOperation::Read, kind);
            }
        }
    }
}

struct Writer<'a> {
    start: &'a Path,
    pwd: Option<&'a str>,
    home: Option<&'a str>,
    braces: bool,
    cdpath: bool,
    budget: Budget,
    matched: Vec<PathBuf>,
}

/// One parsed line.
struct Line<'tree, 'a> {
    source: &'a str,
    commands: Vec<Node<'tree>>,
    /// Whether a job started with `&` runs beside the other commands.
    jobs: bool,
    /// The redirects that create a file, with its name when it is written
    /// out.
    outputs: Vec<(Node<'tree>, Option<String>)>,
    /// What is known already about each command: its folder, and where it
    /// changes names.
    folders: RefCell<HashMap<usize, Option<PathBuf>>>,
    places: RefCell<HashMap<usize, Option<Rc<Vec<Place>>>>>,
}

/// The answer for `node`, from `known` or else from `find`. A question about
/// `node` that comes up while `find` looks for the answer gets "not known".
/// In a pipeline each command may run before the others, so finding where
/// one runs can lead back to itself.
fn once<T: Clone>(
    known: &RefCell<HashMap<usize, Option<T>>>,
    node: Node<'_>,
    find: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if let Some(known) = known.borrow().get(&node.id()) {
        return known.clone();
    }
    known.borrow_mut().insert(node.id(), None);
    let found = find();
    known.borrow_mut().insert(node.id(), found.clone());
    found
}

impl<'tree> Line<'tree, '_> {
    fn head(&self, command: Node<'_>) -> Option<String> {
        let name = node_text(self.source, command.child_by_field_name("name")?);
        if name == "[" {
            return Some(name.to_owned());
        }
        decode_literal_word(name)
    }

    /// The words of `command` after its name.
    fn arguments(&self, command: Node<'tree>) -> Option<Vec<Node<'tree>>> {
        redirect_args::arguments(command, self.source)
    }

    fn literals(&self, command: Node<'tree>) -> Option<Vec<String>> {
        self.arguments(command)?
            .into_iter()
            .map(|word| decode_literal_word(node_text(self.source, word)))
            .collect()
    }
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count()).filter_map(move |index| node.child(index as u32))
}

fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.parent(), Node::parent)
}

fn contains(outer: Node<'_>, inner: Node<'_>) -> bool {
    outer.start_byte() <= inner.start_byte() && inner.end_byte() <= outer.end_byte()
}

fn preorder<'tree>(root: Node<'tree>) -> Vec<Node<'tree>> {
    let mut out = Vec::new();
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        out.push(node);
        let first = pending.len();
        pending.extend(children(node));
        pending[first..].reverse();
    }
    out
}

/// Whether the line holds only syntax and commands that leave the shell's
/// variables and settings alone.
fn is_plain(nodes: &[Node<'_>], line: &Line<'_, '_>) -> bool {
    // `{HOME}>file` puts the number of the open file into `HOME`.
    let sets_variable = line.source.split_inclusive(['<', '>']).any(|before| {
        let name = before
            .strip_suffix(['<', '>'])
            .and_then(|before| before.strip_suffix('}'))
            .and_then(|before| Some(before.rsplit_once('{')?.1));
        name.is_some_and(|name| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    });
    !sets_variable
        && nodes.iter().all(|node| {
            !node.is_error()
                && !node.is_missing()
                && node.kind() != "(("
                && (!node.is_named()
                    || home_words::PLAIN_SYNTAX.contains(&node.kind())
                    || MORE_SYNTAX.contains(&node.kind()))
        })
        && line.commands.iter().all(|&command| {
            line.head(command)
                .is_some_and(|head| !home_words::MAY_CHANGE_HOME.contains(&head.as_str()))
        })
}

impl Writer<'_> {
    /// `source` with its next loop, words or `find` replaced; `None` when
    /// nothing is left to replace.
    fn round(&mut self, source: &str) -> Option<String> {
        let tree = parse_tree(source)?;
        let nodes = preorder(tree.root_node());
        let mut commands = Vec::new();
        collect_commands(tree.root_node(), &mut commands);
        let line = Line {
            source,
            commands,
            jobs: nodes.iter().any(|node| node.kind() == "&"),
            outputs: nodes
                .iter()
                .filter(|redirect| super::writes_file(source, **redirect))
                .map(|&redirect| {
                    let target = redirect
                        .child_by_field_name("destination")
                        .and_then(|target| decode_literal_word(node_text(source, target)));
                    (redirect, target)
                })
                .collect(),
            folders: RefCell::default(),
            places: RefCell::default(),
        };
        if !is_plain(&nodes, &line) {
            return None;
        }
        let edits = nodes
            .iter()
            .filter(|node| node.kind() == "for_statement")
            .find_map(|&node| {
                Some(vec![(
                    node.byte_range(),
                    self.unrolled(&line, &nodes, node)?,
                )])
            })
            .or_else(|| Some(self.words(&line)).filter(|edits| !edits.is_empty()))
            .or_else(|| {
                line.commands
                    .iter()
                    .find_map(|&node| Some(vec![(node.byte_range(), self.found(&line, node)?)]))
            })?;
        let mut out = source.to_owned();
        for (range, text) in edits.into_iter().rev() {
            out.replace_range(range, &text);
        }
        Some(out)
    }

    /// The words of `word`, when nothing that runs before `node` can change
    /// them.
    fn expand(&mut self, line: &Line<'_, '_>, node: Node<'_>, word: Node<'_>) -> Option<Found> {
        // The grammar leaves the `$` of `$""a` out of the word. Quoting the
        // rest would give `$'a'`, another kind of quote.
        if line.source[..word.start_byte()].ends_with('$') {
            return None;
        }
        let raw = node_text(line.source, word);
        if let Some(text) = decode_literal_word(raw) {
            return Some(Found {
                words: vec![text],
                ..Found::default()
            });
        }
        let cwd = self.folder_at(line, node);
        let moves = line
            .commands
            .iter()
            .any(|&command| changes_folder(line, command));
        let setting = Setting {
            cwd: cwd.as_deref(),
            home: self.home,
            pwd: self.pwd.filter(|_| !moves),
            braces: self.braces,
            reading: Reading::Exact,
        };
        let found = words::expand(raw, &setting, &mut self.budget)?;
        if found
            .folders
            .iter()
            .any(|folder| self.may_change(line, node, folder))
        {
            return None;
        }
        Some(found)
    }

    /// The words of the known commands that bash replaces.
    fn words(&mut self, line: &Line<'_, '_>) -> Vec<(std::ops::Range<usize>, String)> {
        let mut edits = Vec::new();
        for &command in &line.commands {
            // The commands of a loop that stays a loop run more than once.
            if ancestors(command).any(|node| node.kind() == "for_statement") {
                continue;
            }
            let Some(program) = line.head(command).and_then(|head| Program::named(&head)) else {
                continue;
            };
            let Some(arguments) = line.arguments(command) else {
                continue;
            };
            // Only the copy programs and `find -exec` need the full text of
            // `~/notes`. To others it would also look like reading all of the
            // folder, which `ls ~` doesn't.
            let spells_home = matches!(program, Program::Last { .. })
                || arguments
                    .iter()
                    .any(|&word| node_text(line.source, word) == "-exec");
            let found: Vec<_> = arguments
                .iter()
                .map(|&word| self.expand(line, command, word))
                .collect();
            for (index, node) in arguments.iter().enumerate() {
                let Some(words) = &found[index] else { continue };
                let raw = node_text(line.source, *node);
                if decode_literal_word(raw).is_some()
                    || !(spells_home || raw.contains(['*', '?', '[', '{', '$']))
                    || (words.unordered && !program.takes_any_order(&found, index))
                {
                    continue;
                }
                if let Some(text) = spelled(&words.words) {
                    self.matched.extend(words.matched.iter().cloned());
                    edits.push((node.byte_range(), text));
                }
            }
        }
        edits
    }

    /// The `for` loop at `node` as one copy of its body for each turn.
    fn unrolled(
        &mut self,
        line: &Line<'_, '_>,
        nodes: &[Node<'_>],
        node: Node<'_>,
    ) -> Option<String> {
        // An outer loop that stays a loop runs this one more than once.
        if ancestors(node).any(|node| node.kind() == "for_statement")
            // `select` looks the same, but asks the person.
            || node.child(0)?.kind() != "for"
            || !children(node).any(|child| child.kind() == "in")
        {
            return None;
        }
        let variable = node_text(line.source, node.child_by_field_name("variable")?);
        if !variable.starts_with(|c: char| c.is_ascii_lowercase()) {
            return None;
        }
        let body = node.child_by_field_name("body")?;
        let (start, end) = (body.child(0)?, body.child(body.child_count() as u32 - 1)?);
        if (start.kind(), end.kind()) != ("do", "done") {
            return None;
        }
        let inside = |other: &&Node<'_>| contains(body, **other);
        // `break` and `continue` leave out turns or parts of them.
        if line.commands.iter().any(|&command| {
            contains(body, command)
                && line.head(command).is_none_or(|head| {
                    matches!(head.as_str(), "break" | "continue" | "return" | "exit")
                })
        }) || nodes
            .iter()
            .filter(inside)
            .any(|node| matches!(node.kind(), "comment" | "&"))
        {
            return None;
        }
        if let Some(spread) = self.spread(line, node, variable) {
            return spread;
        }
        // Each place in the body where bash puts the variable's value.
        let mut places = Vec::new();
        for name in nodes.iter().filter(|name| {
            name.kind() == "variable_name" && node_text(line.source, **name) == variable
        }) {
            let parent = name.parent()?;
            if parent.id() == node.id() {
                continue;
            }
            let whole = node_text(line.source, parent);
            if !contains(body, *name)
                || ![format!("${variable}"), format!("${{{variable}}}")].contains(&whole.to_owned())
            {
                return None;
            }
            let in_string = ancestors(parent).any(|node| node.kind() == "string");
            // The braces of a redirect's target are not spread above.
            if !in_string
                && !whole.ends_with('}')
                && line.source[parent.end_byte()..].starts_with(['{', '}', ','])
            {
                return None;
            }
            places.push((parent.byte_range(), in_string));
        }
        let mut turns = Vec::new();
        let mut unordered = false;
        let mut matched = Vec::new();
        let mut cursor = node.walk();
        let values: Vec<_> = node.children_by_field_name("value", &mut cursor).collect();
        for value in values {
            let found = self.expand(line, node, value)?;
            unordered |= found.unordered;
            matched.extend(found.matched);
            turns.extend(found.words);
        }
        let from = start.end_byte();
        let text = line.source[from..end.start_byte()]
            .trim_end()
            .trim_end_matches(';')
            .trim_end();
        if text.trim_start().is_empty() || turns.is_empty() {
            return None;
        }
        let mut commands = Vec::new();
        for turn in &turns {
            let mut command = text.to_owned();
            for (range, in_string) in places.iter().rev() {
                let value = if *in_string {
                    in_double_quotes(turn)
                } else if words::plain(turn) {
                    format!("'{turn}'")
                } else {
                    return None;
                };
                command.replace_range(range.start - from..range.end - from, &value);
            }
            commands.push(command.trim_start().to_owned());
        }
        let line = sequence(commands, unordered)?;
        self.matched.extend(matched);
        Some(line)
    }

    /// The loop at `node` with the braces beside its variable spread, since
    /// the shell does that first: `$f{a,b}` is `$fa $fb`. `None` when it has
    /// none, and `Some(None)` when what they give isn't known.
    fn spread(
        &mut self,
        line: &Line<'_, '_>,
        node: Node<'_>,
        variable: &str,
    ) -> Option<Option<String>> {
        let mut edits = Vec::new();
        for &command in line.commands.iter().filter(|_| self.braces) {
            if !contains(node, command) {
                continue;
            }
            for word in line.arguments(command).unwrap_or_default() {
                let raw = node_text(line.source, word);
                if raw.contains(&format!("${variable}")) && braces::any(raw) {
                    let Some(words) = braces::spread_beside(raw, variable, &mut self.budget) else {
                        return Some(None);
                    };
                    edits.push((word.byte_range(), words));
                }
            }
        }
        if edits.is_empty() {
            return None;
        }
        let mut out = line.source[node.byte_range()].to_owned();
        for (range, words) in edits.into_iter().rev() {
            let from = node.start_byte();
            out.replace_range(range.start - from..range.end - from, &words);
        }
        Some(Some(out))
    }

    /// `find … -exec` as the search without it and the commands it runs.
    fn found(&mut self, line: &Line<'_, '_>, node: Node<'_>) -> Option<String> {
        if line.head(node)? != "find" || ancestors(node).any(|node| node.kind() == "for_statement")
        {
            return None;
        }
        let words = line.literals(node)?;
        let search = Search::read(&words)?;
        let mut files = Vec::new();
        for &root in &search.roots {
            let cwd = self.folder_at(line, node);
            let place = if root.starts_with('/') {
                PathBuf::from(root)
            } else {
                cwd?.join(root)
            };
            // `find` doesn't follow a link it is given, unless a `/` follows.
            if place.symlink_metadata().ok()?.is_symlink() {
                return None;
            }
            let physical = std::fs::canonicalize(&place).ok()?;
            if words::own_place(&physical)
                || self.may_change(line, node, &physical)
                || self.may_lead_elsewhere(line, node, &place)
                || self.adds_below(line, node, search.command, &physical)
            {
                return None;
            }
            let mut pending = vec![(root.to_owned(), physical, 0)];
            while let Some((written, path, depth)) = pending.pop() {
                self.budget.entry()?;
                let kind = path.symlink_metadata().ok()?.file_type();
                if search.takes(&written, kind, depth) {
                    if !kind.is_symlink() {
                        self.matched.push(path.clone());
                    }
                    files.push(written.clone());
                }
                if !kind.is_dir() || search.deepest.is_some_and(|deepest| depth >= deepest) {
                    continue;
                }
                if self.may_change(line, node, &path) {
                    return None;
                }
                for entry in std::fs::read_dir(&path).ok()? {
                    let name = entry.ok()?.file_name().into_string().ok()?;
                    let slash = if written.ends_with('/') { "" } else { "/" };
                    let below = format!("{written}{slash}{name}");
                    pending.push((below, path.join(name), depth + 1));
                }
            }
        }
        files.sort_unstable();
        self.budget.words(files.len())?;
        let mut commands = vec![spelled(
            &std::iter::once("find".to_owned())
                .chain(words[..search.exec].iter().cloned())
                .collect::<Vec<_>>(),
        )?];
        if search.together {
            if !files.is_empty() {
                let mut command = search.command.to_vec();
                command.pop();
                command.extend(files);
                commands.push(spelled(&command)?);
            }
            return sequence(commands, false);
        }
        let unordered = files.len() > 1;
        let each = files.iter().map(|file| {
            spelled(
                &search
                    .command
                    .iter()
                    .map(|word| word.replace("{}", file))
                    .collect::<Vec<_>>(),
            )
        });
        commands.extend(each.collect::<Option<Vec<_>>>()?);
        sequence(commands, unordered)
    }

    /// Whether `command`, which `find` runs, may add names below `root`.
    /// `find` comes to those as well.
    fn adds_below(
        &self,
        line: &Line<'_, '_>,
        node: Node<'_>,
        command: &[String],
        root: &Path,
    ) -> bool {
        const ADDS: &[&str] = &[
            "cp", "install", "ln", "mkdir", "mv", "rsync", "tar", "touch", "zip",
        ];
        ADDS.contains(&command[0].as_str())
            && command[1..].iter().any(|word| {
                if word.contains("{}") {
                    return word != "{}";
                }
                // An option may hold the folder: `--target-directory=sub`.
                if word.starts_with('-') {
                    return word.contains('=') || (word.len() > 2 && word.contains('t'));
                }
                self.place(line, node, word).is_none_or(|place| {
                    place.physical.starts_with(root) || root.starts_with(&place.physical)
                })
            })
    }

    /// The folder that `node` runs in; `None` when the scan can't tell.
    fn folder_at(&self, line: &Line<'_, '_>, node: Node<'_>) -> Option<PathBuf> {
        once(&line.folders, node, || self.followed_folder(line, node))
    }

    fn followed_folder(&self, line: &Line<'_, '_>, node: Node<'_>) -> Option<PathBuf> {
        let mut folder = self.start.to_owned();
        for &command in &line.commands {
            if command.start_byte() >= node.start_byte() || !changes_folder(line, command) {
                continue;
            }
            if line.jobs {
                return None;
            }
            match moves_before(command, node) {
                None => return None,
                Some(false) => continue,
                Some(true) => {}
            }
            let [target] = &self.known_words(line, command)?[..] else {
                return None;
            };
            if line.head(command)? != "cd"
                || target.is_empty()
                || target.starts_with('-')
                || target.split('/').any(|name| name == "..")
                || (self.cdpath && !target.starts_with(['/', '.']))
            {
                return None;
            }
            // When a redirect fails, the shell doesn't run the `cd`.
            if !redirect_args::owned(command)
                .iter()
                .all(|&redirect| always_opens(line, redirect))
            {
                return None;
            }
            folder.push(target);
            let physical = std::fs::canonicalize(&folder).ok()?;
            if self.may_change(line, command, &physical)
                || self.may_lead_elsewhere(line, command, &folder)
                || !may_enter(&physical)
            {
                return None;
            }
        }
        Some(folder)
    }

    /// Whether a command that runs before `node`, or beside it, may add, take
    /// away or replace names in `folder`, or `folder` itself.
    fn may_change(&self, line: &Line<'_, '_>, node: Node<'_>, folder: &Path) -> bool {
        let stage = |command: Node<'_>| {
            ancestors(node).any(|outer| outer.kind() == "pipeline" && contains(outer, command))
        };
        line.commands.iter().any(|&command| {
            command.id() != node.id()
                && !contains(node, command)
                && (line.jobs || command.start_byte() < node.start_byte() || stage(command))
                && self
                    .changed_places(line, command)
                    .is_none_or(|places| places.iter().any(|place| place.touches(folder)))
        }) || line.outputs.iter().any(|(redirect, target)| {
            // Bash opens a command's own redirects after its words are known,
            // but those of a group or a loop before.
            let own = node.kind() == "command"
                && redirect_args::owned(node)
                    .iter()
                    .any(|own| own.id() == redirect.id());
            let first = !own
                && (line.jobs
                    || redirect.start_byte() < node.start_byte()
                    || redirect
                        .parent()
                        .is_some_and(|statement| contains(statement, node)));
            first
                && target
                    .as_deref()
                    .and_then(|target| self.place(line, *redirect, target))
                    .is_none_or(|place| place.touches(folder))
        })
    }

    /// Whether such a command may change a link that `path` runs through.
    fn may_lead_elsewhere(&self, line: &Line<'_, '_>, node: Node<'_>, path: &Path) -> bool {
        words::links_on_the_way(path)
            .iter()
            .any(|link| self.may_change(line, node, link))
    }

    /// The words of `command`, when none of them depends on what is on disk.
    fn known_words(&self, line: &Line<'_, '_>, command: Node<'_>) -> Option<Vec<String>> {
        let setting = Setting {
            cwd: None,
            home: self.home,
            pwd: None,
            braces: self.braces,
            reading: Reading::Exact,
        };
        let mut known = Vec::new();
        for word in line.arguments(command)? {
            let raw = node_text(line.source, word);
            if let Some(text) = decode_literal_word(raw) {
                known.push(text);
            } else if raw.contains(['*', '?', '[']) {
                return None;
            } else {
                known.extend(words::expand(raw, &setting, &mut Budget::new())?.words);
            }
        }
        Some(known)
    }

    /// Where `command` changes names; `None` for anywhere.
    fn changed_places(&self, line: &Line<'_, '_>, command: Node<'_>) -> Option<Rc<Vec<Place>>> {
        once(&line.places, command, || {
            self.read_places(line, command).map(Rc::new)
        })
    }

    fn read_places(&self, line: &Line<'_, '_>, command: Node<'_>) -> Option<Vec<Place>> {
        let head = line.head(command)?;
        if matches!(
            head.as_str(),
            "cd" | "pwd" | "sleep" | "date" | ":" | "[" | "test"
        ) || super::super::working_directory::reads_command(command, line.source, &[], &head)
            == Some(true)
        {
            return Some(Vec::new());
        }
        if head == "find" && Search::only_lists(&line.literals(command)?) {
            return Some(Vec::new());
        }
        let words = self.known_words(line, command)?;
        // Names after `--` may begin with a dash, and `mv` also takes the
        // folder it writes to inside an option: `-tsub`, `--target-dir=sub`.
        if words.iter().any(|word| {
            word == "--" || (head == "mv" && word.starts_with('-') && word.contains('t'))
        }) {
            return None;
        }
        let words: Vec<Option<String>> = words.into_iter().map(Some).collect();
        let named = |words: &[Option<String>]| {
            words
                .iter()
                .flatten()
                .filter(|word| !word.starts_with('-'))
                .map(|word| self.place(line, command, word))
                .collect::<Option<Vec<_>>>()
        };
        match head.as_str() {
            "mkdir" => Some(
                named(&words)?
                    .into_iter()
                    .filter(|place| !place.written.is_dir())
                    .map(|place| Place {
                        below: false,
                        ..place
                    })
                    .collect(),
            ),
            "touch" | "rm" | "rmdir" | "chmod" | "mv" => named(&words),
            "cp" => {
                let mut places = Vec::new();
                for reading in super::super::copy_options::readings(&head, &words)? {
                    let (destination, sources) = reading.split()?;
                    let mut place = self.place(line, command, destination.as_deref()?)?;
                    if reading.has(&["-s", "-l", "--symbolic-link", "--link", "--parents"]) {
                        return None;
                    }
                    let keeps_links = [
                        "-r",
                        "-R",
                        "-a",
                        "-P",
                        "-d",
                        "--recursive",
                        "--archive",
                        "--no-dereference",
                    ];
                    // A link that is copied, or lies where a tree is copied
                    // to, may lead the copy anywhere.
                    if reading.has(&keeps_links) {
                        for source in sources {
                            let source = self.place(line, command, source.as_deref()?)?;
                            if !source.written.exists() || !without_links(&source.written) {
                                return None;
                            }
                        }
                        if !without_links(&place.physical) {
                            return None;
                        }
                    }
                    if place.written.is_dir() {
                        place.holder = None;
                    }
                    places.push(place);
                }
                Some(places)
            }
            _ => None,
        }
    }

    fn place(&self, line: &Line<'_, '_>, node: Node<'_>, word: &str) -> Option<Place> {
        if word.split('/').any(|name| name == "..") {
            return None;
        }
        let written = if word.starts_with('/') {
            PathBuf::from(word)
        } else {
            // Commands are read from the start of the line, so the folder of
            // this one doesn't depend on `node`'s own.
            self.folder_at(line, node)?.join(word)
        };
        // Writing to a link that leads to nothing makes a file elsewhere.
        if written.is_symlink() && !written.exists() {
            return None;
        }
        Some(Place {
            // The folder in which the first missing name appears.
            holder: written
                .ancestors()
                .skip(1)
                .find(|path| path.is_dir())
                .map(resolve_on_disk),
            physical: resolve_on_disk(&written),
            written,
            below: true,
        })
    }
}

/// A path that a command may change.
struct Place {
    written: PathBuf,
    physical: PathBuf,
    /// The folder that gets or loses a name.
    holder: Option<PathBuf>,
    /// Whether names below the path may change as well.
    below: bool,
}

/// Whether there is no link at or below `path`, looking at a few thousand
/// names at most.
fn without_links(path: &Path) -> bool {
    let mut left = 4_000;
    let mut pending = vec![path.to_owned()];
    while let Some(path) = pending.pop() {
        let Ok(kind) = path.symlink_metadata().map(|metadata| metadata.file_type()) else {
            // Nothing is there yet.
            continue;
        };
        if kind.is_symlink() {
            return false;
        }
        if !kind.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&path) else {
            return false;
        };
        for entry in entries {
            left -= 1;
            let Ok(entry) = entry else { return false };
            if left == 0 {
                return false;
            }
            pending.push(entry.path());
        }
    }
    true
}

impl Place {
    fn touches(&self, folder: &Path) -> bool {
        let exists = folder.is_dir();
        if cfg!(target_os = "macos") {
            // Letter case and the way an accent is stored don't make another
            // name there.
            let fold = |path: &Path| {
                let text = path.to_string_lossy().to_lowercase();
                PathBuf::from(text.replace(|c: char| !c.is_ascii(), ""))
            };
            let place = Self {
                written: fold(&self.written),
                physical: fold(&self.physical),
                holder: self.holder.as_deref().map(fold),
                below: self.below,
            };
            return place.holds(&fold(folder), exists);
        }
        self.holds(folder, exists)
    }

    fn holds(&self, folder: &Path, exists: bool) -> bool {
        if !exists {
            // The command may make the folder, or part of the way to it.
            return [&self.physical, &self.written]
                .iter()
                .any(|place| place.starts_with(folder) || folder.starts_with(place));
        }
        self.holder.as_deref() == Some(folder)
            || (self.below
                && (folder.starts_with(&self.physical) || folder.starts_with(&self.written)))
    }
}

/// `time` is no program to the shell: `time cd sub` changes its folder.
fn changes_folder(line: &Line<'_, '_>, command: Node<'_>) -> bool {
    line.head(command)
        .is_none_or(|head| matches!(head.as_str(), "cd" | "pushd" | "popd" | "time"))
}

/// Whether opening `redirect` can't fail.
fn always_opens(line: &Line<'_, '_>, redirect: Node<'_>) -> bool {
    redirect
        .child_by_field_name("destination")
        .is_some_and(|target| node_text(line.source, target) == "/dev/null")
}

/// Whether the shell that runs `node` has always done the earlier `cd`
/// `command` by then. `None` when it may or may not have.
fn moves_before(command: Node<'_>, node: Node<'_>) -> Option<bool> {
    let mut inner = command;
    // Whether the command at `inner` runs whenever its parent does.
    while let Some(outer) = inner.parent() {
        match outer.kind() {
            "list" => {
                if contains(outer, node) {
                    return all_and(outer).then_some(true);
                }
                if outer.child(0).is_none_or(|first| first.id() != inner.id()) {
                    return None;
                }
            }
            // The same for the redirects of a group.
            "redirected_statement" if inner.kind() == "command" => {}
            "program" | "compound_statement" if contains(outer, node) => return Some(true),
            "compound_statement" => {}
            "subshell" => return Some(contains(outer, node)),
            _ => return None,
        }
        inner = outer;
    }
    None
}

/// Whether the commands of a list are joined by `&&` alone.
fn all_and(list: Node<'_>) -> bool {
    children(list).all(|child| child.kind() != "||" && (child.kind() != "list" || all_and(child)))
}

fn may_enter(folder: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(folder.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` ends with a NUL and lives through the call.
    folder.is_dir() && unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0
}

/// `words` as bash words. `None` when a later check could read one of them
/// as something else.
fn spelled(words: &[String]) -> Option<String> {
    let words: Option<Vec<_>> = words
        .iter()
        .map(|word| {
            let quoted = quote(word);
            (decode_literal_word(&quoted)? == *word).then_some(quoted)
        })
        .collect();
    Some(words?.join(" "))
}

fn in_double_quotes(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `commands` as one group. When their order isn't known, they are also read
/// the other way round: then each stands before every other one once, so a
/// link one of them makes counts for all the rest.
fn sequence(mut commands: Vec<String>, unordered: bool) -> Option<String> {
    if unordered && commands.len() > 1 {
        let back: Vec<_> = commands.iter().rev().skip(1).cloned().collect();
        commands.extend(back);
    }
    (commands.len() <= MAX_COMMANDS).then(|| format!("{{ {}; }}", commands.join("; ")))
}

/// What the order of a program's words means.
enum Program {
    /// It treats all its operands alike.
    Alike { values: &'static str },
    /// Its first operand means something else.
    First { values: &'static str },
    /// `tar`, whose first word may hold options without a dash. The operand
    /// after those is the archive.
    Archive { values: &'static str },
    /// Its last operand is where it writes, unless `-t` names that.
    Last { values: &'static str },
    /// Only single words are replaced.
    Fixed,
}

impl Program {
    /// The commands whose words are replaced: those the scan asks a question
    /// about when it can't read a word. `values` are the option letters that
    /// take the next word on some system.
    fn named(head: &str) -> Option<Self> {
        Some(match head {
            "rm" | "rmdir" | "cat" | "wc" => Self::Alike { values: "" },
            "ls" => Self::Alike { values: "DITw" },
            "du" => Self::Alike { values: "BIXdt" },
            "head" | "tail" => Self::Alike { values: "bcns" },
            "mkdir" => Self::Alike { values: "mZ" },
            "touch" => Self::Alike { values: "Adrt" },
            "stat" => Self::Alike { values: "cft" },
            "file" => Self::Alike { values: "FPefm" },
            "chmod" | "chown" | "chgrp" => Self::First { values: "" },
            "sed" => Self::First { values: "efilE" },
            "grep" | "egrep" | "fgrep" => Self::First { values: "ABCDdefm" },
            "zip" => Self::First {
                values: "OPZbinstx",
            },
            "tar" => Self::Archive {
                values: "CFHIKLNTVXbfgs",
            },
            "cp" | "mv" | "ln" => Self::Last { values: "St" },
            "install" => Self::Last {
                values: "BDSfglmot",
            },
            // `scp` is left out: it writes through links at its destination,
            // which nothing checks.
            "rsync" => Self::Last { values: "BMTef" },
            "find" | "unzip" => Self::Fixed,
            _ => return None,
        })
    }

    /// Whether the names of the word at `index` may come in any order.
    fn takes_any_order(&self, words: &[Option<Found>], index: usize) -> bool {
        let known = |index: usize| words[index].as_ref();
        // An option among the names may take the name after it as its value.
        if known(index).is_none_or(|word| word.words.iter().any(|name| name.starts_with('-'))) {
            return false;
        }
        let (values, first) = match self {
            Self::Alike { values } | Self::Last { values } => (*values, 0),
            Self::First { values } => (*values, 1),
            Self::Archive { values } => {
                let dashed = known(0)
                    .and_then(|word| word.words.first())
                    .is_some_and(|word| word.starts_with('-'));
                (*values, if dashed { 1 } else { 2 })
            }
            Self::Fixed => return false,
        };
        let before: Option<Vec<&Found>> = (0..index).map(known).collect();
        let Some(before) = before else { return false };
        let operands = before
            .iter()
            .filter(|word| !word.unordered)
            .flat_map(|word| &word.words)
            .filter(|word| !word.starts_with('-'))
            .count();
        // The word before may be an option that takes this one as its value.
        let taken = before.last().is_some_and(|word| {
            word.words.iter().any(|word| takes_next(word, values))
                || (word.unordered && word.words.iter().any(|word| word.starts_with('-')))
        });
        let written = match self {
            Self::Last { .. } => {
                let last = words.len() - 1;
                let ordered = |word: Option<&Found>| word.is_some_and(|word| !word.unordered);
                (index < last && ordered(known(last)))
                    || before.iter().any(|word| {
                        word.words
                            .iter()
                            .any(|word| word == "-t" || word.starts_with("--target-directory"))
                    })
            }
            _ => true,
        };
        written && !taken && operands >= first
    }
}

/// Whether the option `word` may take the next word as its value.
fn takes_next(word: &str, values: &str) -> bool {
    const FLAGS: &[&str] = &[
        "--",
        "--all",
        "--archive",
        "--delete",
        "--force",
        "--human-readable",
        "--ignore-case",
        "--interactive",
        "--line-number",
        "--no-clobber",
        "--parents",
        "--progress",
        "--recursive",
        "--stats",
        "--summarize",
        "--update",
        "--verbose",
    ];
    if let Some(long) = word.strip_prefix("--") {
        return !long.contains('=') && !FLAGS.contains(&word);
    }
    word.strip_prefix('-')
        .and_then(|letters| letters.chars().last())
        .is_some_and(|letter| values.contains(letter))
}

/// The parts of a `find` command that the scan can follow.
struct Search<'a> {
    roots: Vec<&'a str>,
    /// The place of `-exec` in the words.
    exec: usize,
    /// The command it runs, with `{}` for the file.
    command: &'a [String],
    /// Whether one command gets all the files (`+`).
    together: bool,
    deepest: Option<usize>,
    highest: usize,
    kind: Option<char>,
    names: Vec<Pattern>,
}

impl<'a> Search<'a> {
    /// Tests with one value that only narrow down what is found.
    const NARROWS: &'static [&'static str] = &[
        "-iname", "-ipath", "-mmin", "-mtime", "-newer", "-path", "-perm", "-size", "-user",
    ];

    fn read(words: &'a [String]) -> Option<Self> {
        let rooted = words.iter().position(|word| word.starts_with('-'))?;
        let roots: Vec<&str> = words[..rooted].iter().map(String::as_str).collect();
        if roots.is_empty()
            || roots
                .iter()
                .any(|root| root.is_empty() || root.starts_with(['(', '!', ')', ',']))
        {
            return None;
        }
        let mut search = Self {
            roots,
            exec: 0,
            command: &[],
            together: false,
            deepest: None,
            highest: 0,
            kind: None,
            names: Vec::new(),
        };
        let mut index = rooted;
        loop {
            let value = words.get(index + 1);
            match words.get(index)?.as_str() {
                "-exec" => break,
                "-maxdepth" => search.deepest = Some(value?.parse().ok()?),
                "-mindepth" => search.highest = value?.parse().ok()?,
                "-type" => {
                    let kind = value?.as_str();
                    search.kind = Some(match kind {
                        "f" | "d" | "l" => kind.chars().next()?,
                        _ => return None,
                    });
                }
                "-name" => search.names.push(Pattern::of_find(value?)),
                word if Self::NARROWS.contains(&word) => {
                    value?;
                }
                _ => return None,
            }
            index += 2;
        }
        search.exec = index;
        let rest = &words[index + 1..];
        let (end, command) = rest.split_last()?;
        search.command = command;
        search.together = match end.as_str() {
            ";" => false,
            "+" if command.last()? == "{}" => {
                // `find` gives the files in an order of its own, so which one
                // is the first or the last isn't known.
                let operands = command[1..].iter().filter(|word| !word.starts_with('-'));
                match Program::named(command.first()?)? {
                    Program::Alike { .. } => {}
                    Program::First { .. } if operands.count() > 1 => {}
                    Program::Last { .. } if command.iter().any(|word| word == "-t") => {}
                    _ => return None,
                }
                true
            }
            _ => return None,
        };
        // A `;` or `+` further ahead ends the command there.
        let ends = |word: &String| word == ";" || (word == "+" && !search.together);
        let known = matches!(Program::named(command.first()?), Some(program) if !matches!(program, Program::Fixed));
        let once = command.iter().filter(|word| word.contains("{}")).count();
        (known && !command.iter().any(ends) && (!search.together || once == 1)).then_some(search)
    }

    /// Whether `find` with these words does nothing with what it finds.
    fn only_lists(words: &[String]) -> bool {
        const ACTS: &[&str] = &["-delete", "-exec", "-execdir", "-ok", "-okdir"];
        !words
            .iter()
            .any(|word| ACTS.contains(&word.as_str()) || word.starts_with("-fp") || word == "-fls")
    }

    fn takes(&self, written: &str, kind: std::fs::FileType, depth: usize) -> bool {
        let name = written.trim_end_matches('/').rsplit('/').next();
        let name = name.unwrap_or_default();
        depth >= self.highest
            && self.kind.is_none_or(|wanted| match wanted {
                'f' => kind.is_file(),
                'd' => kind.is_dir(),
                _ => kind.is_symlink(),
            })
            // A name that may match counts, which only adds to the checks.
            && self
                .names
                .iter()
                .all(|pattern| pattern.matches(name) != Match::No)
    }
}
