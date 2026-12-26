//! What the permission scan saw in one shell line, for a caller that wants to
//! know it without running the line (the `shell.scan` operation).
//!
//! The scan itself answers another question: what a person must be asked
//! before the line runs. On its way there it knows more than its asks tell:
//! the commands of the line, places it doesn't ask about, why it can't read
//! something. While a report is active on this thread, the scanner hands
//! these facts over at the point where it learns them. Outside a report every
//! function here does nothing, and none of them returns anything the scanner
//! decides on, so the scan before `bash` and the scan of a report are the same.
//!
//! [`places_of`] and [`unreadable_part_of`] listen to a scan that does ask a
//! person, for the places or the unreadable part alone.
//!
//! The one way a report acts on the scan is its time limit: [`checkpoint`]
//! ends the scan by unwinding, and [`scan`] catches that.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use tree_sitter::Node;

mod argv;
mod commands;

pub use commands::Command;
use commands::Commands;

use super::executable_case::{basename, program_name, ExecutableNames};
use super::indirect::{self, Script};
use super::scan::{self, LaunchSyntax};
use super::{network_words, PermissionAsk};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use aft_base::network_share::outside_allowance;
use aft_db::read_fence::NetworkShareGuard;

/// The most commands, places and unreadable parts one report holds, each.
pub const MAX_ENTRIES: usize = 256;
/// The most text of the line one report repeats, with the words of `argv`. A
/// command inside another one is written out twice, so deep nesting could
/// multiply a long line.
const MAX_TEXT: usize = 256 * 1024;
/// Places in the project that a report keeps for the caller's check of
/// protected files.
const MAX_INSIDE: usize = 1024;
/// The longest path a report follows, more than any system allows. The scan
/// looks at each folder of a path, which takes too long for a longer one.
const MAX_PATH: usize = 8192;

/// The language a line is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Posix,
    PowerShell,
}

impl Shell {
    fn of(syntax: LaunchSyntax) -> Self {
        match syntax {
            LaunchSyntax::Posix(_) => Self::Posix,
            LaunchSyntax::PowerShell { .. } => Self::PowerShell,
        }
    }
}

/// Why the scan can't tell everything a line does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// A name or program is known only when the line runs.
    Dynamic,
    /// The scanner doesn't read this part of the shell language.
    UnsupportedSyntax,
    /// The line nests or links more than the scanner follows.
    TooComplex,
    /// The line starts another shell with text the scanner can't follow.
    StartsOtherShell,
    /// The report is full, or its time is over.
    Limit,
    Other,
}

/// A part of the line that the scanner can't read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub reason: Reason,
    pub text: Option<String>,
}

/// A file or folder that the line touches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// The place as the line names it, absolute and without `.` and `..`.
    pub path: PathBuf,
    /// Where `path` leads once its links are followed.
    pub leads_to: PathBuf,
    pub operation: AccessOperation,
    /// Whether the line works in or below a folder, and not on one file.
    pub folder: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub shell: Shell,
    /// The project and working folder with their links followed, as the scan
    /// compares paths with them.
    pub project: PathBuf,
    pub cwd: PathBuf,
    /// The commands of the line in order, each followed by those it starts.
    pub commands: Vec<Command>,
    pub outside: Vec<Place>,
    pub inside: Vec<Place>,
    /// Empty when the scanner read the whole line.
    pub unreadable: Vec<Unreadable>,
}

struct Collector {
    project: PathBuf,
    commands: Commands,
    text_left: usize,
    outside: Vec<Place>,
    inside: Vec<Place>,
    /// The position of each place in its list, by both of its paths.
    known: HashMap<(PathBuf, PathBuf), usize>,
    /// How the line spells a place that a link leads to.
    spelled: HashMap<PathBuf, PathBuf>,
    /// Names the scan found by listing a folder, with that folder. A report
    /// tells only about what the line names, so it gives the folder.
    listed: HashMap<PathBuf, PathBuf>,
    /// Places of an unreadable line that are read or written; the scan
    /// doesn't know which.
    unknown_uses: Vec<PathBuf>,
    unreadable: Vec<Unreadable>,
    /// Whether the readability check that runs now has given its reason.
    explained: bool,
    /// Whether reasons are left out for now (see [`quietly`]).
    quiet: bool,
    limited: bool,
}

thread_local! {
    static COLLECTOR: RefCell<Option<Collector>> = const { RefCell::new(None) };
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    static PLACES: RefCell<Option<Vec<PathBuf>>> = const { RefCell::new(None) };
    /// The outer `Option` is empty when nobody listens.
    static UNREADABLE_PART: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
    /// Set while `partly_read_of` listens, for parts that the report's
    /// `unreadable` list doesn't count (script files, inline code, globs,
    /// variable words). Separate so `shell.scan` reports nothing new.
    static PARTLY_READ: RefCell<Option<bool>> = const { RefCell::new(None) };
}

/// Run `scan`, a scan that asks a person, and also return the places that it
/// checks, with their links followed. For a word with a wildcard these include
/// the folder whose names it matches.
pub fn places_of<T>(scan: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
    struct Restore(Option<Vec<PathBuf>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PLACES.set(self.0.take());
        }
    }
    let _restore = Restore(PLACES.replace(Some(Vec::new())));
    let result = scan();
    (result, PLACES.take().unwrap_or_default())
}

fn note_place(path: &Path) {
    PLACES.with_borrow_mut(|places| {
        if let Some(places) = places.as_mut().filter(|places| places.len() < MAX_INSIDE) {
            places.push(path.to_owned());
        }
    });
}

/// Run `scan`, a scan that asks a person, and also return the first part of
/// the line that it can't read. `None` when it read the whole line, or can't
/// say which part is to blame.
pub fn unreadable_part_of<T>(scan: impl FnOnce() -> T) -> (T, Option<String>) {
    let _restore = RestorePart(UNREADABLE_PART.replace(Some(None)));
    let result = scan();
    (result, UNREADABLE_PART.take().flatten())
}

struct RestorePart(Option<Option<String>>);

impl Drop for RestorePart {
    fn drop(&mut self) {
        UNREADABLE_PART.set(self.0.take());
    }
}

struct RestorePartly(Option<bool>);

impl Drop for RestorePartly {
    fn drop(&mut self) {
        PARTLY_READ.set(self.0.take());
    }
}

/// Note a part of the command that the scanner doesn't read, for
/// `partly_read_of` alone. Only counts while `partly_read_of` is listening on
/// this thread and `quietly` is not running.
pub(super) fn note_partly_read() {
    PARTLY_READ.with_borrow_mut(|slot| {
        if let Some(noted) = slot.as_mut() {
            *noted = true;
        }
    });
}

/// Whether the scanner can't read every part of `command` as the shell tool
/// runs it (`shell` names the shell, or `None` for the tool's own shell), so an
/// escape card for it should carry Approvals' partly-read mark. That covers
/// parts the scanner reports as unreadable on the line (except an ask whose
/// only problem is that walking a copied folder's links used up its budget,
/// since the command's own words were read), script files whose commands the
/// scan doesn't read, interpreter inline code it doesn't read, words with a
/// variable expansion or a glob, and scans that hit a limit. Runs its own scan
/// and changes no permission asks and no `shell.scan` report.
pub fn partly_read_of(
    command: &str,
    project: &Path,
    cwd: &Path,
    shell: Option<Shell>,
    time: Duration,
) -> bool {
    let Some(syntax) = launch_syntax(shell) else {
        return true;
    };
    let _shares = network_share_scope(project);
    let project = scan::resolve_on_disk(project);
    let cwd = scan::resolve_on_disk(cwd);
    let _partly = RestorePartly(PARTLY_READ.replace(Some(false)));
    let active = Active::start(project.clone(), Instant::now() + time);
    let asks = catch_unwind(AssertUnwindSafe(|| {
        if matches!(syntax, LaunchSyntax::Posix(_))
            && !crate::agent_child_env::bash_launch_locale_is_safe(None)
        {
            return vec![scan::parse_failed_ask(true)];
        }
        scan::scan_in_launch_shell(
            command,
            &project,
            &cwd,
            None,
            Some(syntax),
            ExecutableNames::HOST,
            None,
            scan::inherited_cdpath(None),
        )
    }));
    DEADLINE.set(None);
    let asks = match asks {
        Ok(asks) => asks,
        Err(payload) if payload.is::<Stopped>() => return true,
        Err(payload) => resume_unwind(payload),
    };
    let Some(collector) = active.finish() else {
        return true;
    };
    let noted = PARTLY_READ.with_borrow(|slot| slot.unwrap_or(false));
    let ask_unread = asks
        .iter()
        .any(|ask| (ask.unreadable && !ask.copy_budget_only) || ask.reason.is_some());
    collector.limited || noted || !collector.unreadable.is_empty() || ask_unread
}

fn note_unreadable_part(text: &str) {
    UNREADABLE_PART.with_borrow_mut(|part| {
        if let Some(part @ None) = part {
            *part = text_of_line(text).map(str::to_owned);
        }
    });
}

/// `text` without the word that stands for a launcher's input, which isn't in
/// the line. `None` when nothing else is left.
fn text_of_line(text: &str) -> Option<&str> {
    Some(indirect::without_input_word(text.trim()))
        .filter(|text| !text.is_empty() && !indirect::is_input_word(text))
}

/// The payload that unwinds a scan which a report ends.
struct Stopped;

/// The shell a line is read for: `wanted`, or the one the shell tool uses.
/// `None` when the scanner can't read that one on this system.
pub fn shell(wanted: Option<Shell>) -> Option<Shell> {
    launch_syntax(wanted).map(Shell::of)
}

/// Scan `command` as the shell tool would before running it in `cwd`, and
/// report what the scan saw. Returns `None` when the scanner can't read
/// `shell` on this system. After `time` the scan stops, and the report holds
/// what was found by then.
pub fn scan(
    command: &str,
    project: &Path,
    cwd: &Path,
    shell: Shell,
    time: Duration,
) -> Option<Report> {
    let deadline = Instant::now() + time;
    let syntax = launch_syntax(Some(shell))?;
    let _shares = network_share_scope(project);
    let project = scan::resolve_on_disk(project);
    let cwd = scan::resolve_on_disk(cwd);
    let active = Active::start(project.clone(), deadline);
    let asks = catch_unwind(AssertUnwindSafe(|| {
        if matches!(syntax, LaunchSyntax::Posix(_))
            && !crate::agent_child_env::bash_launch_locale_is_safe(None)
        {
            return vec![scan::parse_failed_ask(true)];
        }
        let asks = scan::scan_in_launch_shell(
            command,
            &project,
            &cwd,
            None,
            Some(syntax),
            ExecutableNames::HOST,
            None,
            scan::inherited_cdpath(None),
        );
        checkpoint();
        asks
    }));
    DEADLINE.set(None);
    match asks {
        Ok(asks) => take_asks(asks),
        Err(payload) if payload.is::<Stopped>() => {}
        Err(payload) => resume_unwind(payload),
    }
    let collector = active.finish()?;
    Some(collector.report(Shell::of(syntax), project, cwd))
}

/// Until this is dropped, this thread touches only the network shares on which
/// `project` and the home folder lie. Nobody is asked about a report, so a
/// folder on another share is reported without a look at it. Hold this also
/// while the places of a report are checked.
#[must_use]
pub fn network_share_scope(project: &Path) -> Option<NetworkShareGuard> {
    network_words::scan_scope(project)
}

/// The shell tool's own shell when it matches `wanted`, else another one that
/// the scanner reads on this system.
fn launch_syntax(wanted: Option<Shell>) -> Option<LaunchSyntax> {
    let usual = scan::with_launch_shell(scan::ScanShell::ThisComputer, |syntax| syntax);
    match (wanted, usual) {
        (None, usual) => usual,
        (Some(wanted), Some(usual)) if Shell::of(usual) == wanted => Some(usual),
        (Some(wanted), _) => other_syntax(wanted),
    }
}

#[cfg(windows)]
fn other_syntax(wanted: Shell) -> Option<LaunchSyntax> {
    crate::windows_shell::shell_candidates()
        .iter()
        .filter_map(|shell| scan::windows_launch_syntax(std::slice::from_ref(shell)))
        .find(|syntax| Shell::of(*syntax) == wanted)
}

#[cfg(not(windows))]
fn other_syntax(wanted: Shell) -> Option<LaunchSyntax> {
    Some(match wanted {
        Shell::Posix => LaunchSyntax::Posix(scan::default_shell_syntax()),
        Shell::PowerShell => LaunchSyntax::PowerShell { legacy: false },
    })
}

/// The report of this thread while its scan runs. Dropping it, also when the
/// scan panics, ends the report.
struct Active;

impl Active {
    fn start(project: PathBuf, deadline: Instant) -> Self {
        COLLECTOR.set(Some(Collector {
            project,
            commands: Commands::new(),
            text_left: MAX_TEXT,
            outside: Vec::new(),
            inside: Vec::new(),
            known: HashMap::new(),
            spelled: HashMap::new(),
            listed: HashMap::new(),
            unknown_uses: Vec::new(),
            unreadable: Vec::new(),
            explained: false,
            quiet: false,
            limited: false,
        }));
        DEADLINE.set(Some(deadline));
        Self
    }

    fn finish(self) -> Option<Collector> {
        COLLECTOR.take()
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        DEADLINE.set(None);
        COLLECTOR.set(None);
    }
}

fn with(change: impl FnOnce(&mut Collector)) {
    COLLECTOR.with_borrow_mut(|collector| {
        if let Some(collector) = collector {
            change(collector);
        }
    });
}

pub(super) fn active() -> bool {
    COLLECTOR.with_borrow(Option::is_some)
}

/// End the scan when the time of its report is over. Call this wherever the
/// scan can stay long; it does nothing outside a report.
pub(super) fn checkpoint() {
    if out_of_time() {
        limit_reached();
        stop();
    }
}

/// Whether the time of the report is over. Code that runs inside the parser
/// asks this, because [`checkpoint`] would unwind through the parser's C code.
pub(super) fn out_of_time() -> bool {
    DEADLINE
        .get()
        .is_some_and(|deadline| Instant::now() >= deadline)
}

/// Note that a limit ended the scan, so that the report isn't complete.
pub(super) fn limit_reached() {
    with(|report| report.limited = true);
}

fn stop() -> ! {
    // The scan's guards run while this unwinds and must not stop it again.
    DEADLINE.set(None);
    resume_unwind(Box::new(Stopped));
}

/// Note why the scan can't read `text`, or some part of the line.
pub(super) fn note(reason: Reason, text: Option<&str>) {
    if let Some(text) = text {
        note_unreadable_part(text);
    }
    with(|report| report.note(reason, text));
}

/// Run `read` without taking its reasons for the report: it reads the line for
/// another purpose than the scan, which notes its own.
pub(super) fn quietly<T>(read: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            with(|report| report.quiet = false);
        }
    }
    with(|report| report.quiet = true);
    let _restore = Restore;
    let _part = RestorePart(UNREADABLE_PART.take());
    let _partly = RestorePartly(PARTLY_READ.take());
    read()
}

/// The line names the network folders in `asks`, which nobody may look at yet.
/// The scan ends here, because every further step could look at them, so the
/// report can miss other places. `read_commands` reads the commands alone.
pub(super) fn shares(asks: &[PermissionAsk], read_commands: impl FnOnce()) {
    // Without a folder the line was only too long to read, which is noted.
    if !active() || asks.iter().all(|ask| ask.targets.is_empty()) {
        return;
    }
    with(|report| {
        for target in asks.iter().flat_map(|ask| &ask.targets) {
            // What the line does there isn't known, which counts as a write.
            report.place(&target.path, AccessOperation::Write, true);
        }
    });
    read_commands();
    note(Reason::Other, None);
}

/// Pass on `parsed`, and note that the scanner doesn't read the line when it
/// is `None`. A scan that its limit stopped says nothing about the line's
/// syntax, and [`limit_reached`] names that reason.
pub(super) fn parsed<T>(parsed: Option<T>) -> Option<T> {
    if parsed.is_none() && !super::scan_limit::expired() {
        with(|report| {
            let too_deep = report
                .unreadable
                .last()
                .is_some_and(|last| last.reason == Reason::TooComplex);
            if !too_deep {
                report.note(Reason::UnsupportedSyntax, None);
            }
        });
    }
    parsed
}

/// A new readability check starts, which will give its own reason.
pub(super) fn begin_check() {
    with(|report| report.explained = false);
}

/// Note that the readability check stopped at `node`. The check ends at its
/// first problem and passes that on through the enclosing nodes, so only the
/// first, innermost call counts. Always returns `None`, the check's answer.
pub(super) fn cannot_read<T>(node: Node<'_>, source: &str) -> Option<T> {
    let text = &source[node.byte_range()];
    note_unreadable_part(text);
    with(|report| {
        if !report.explained {
            report.note(reason_at(node, source), Some(text));
        }
    });
    None
}

fn reason_at(node: Node<'_>, source: &str) -> Reason {
    match node.kind() {
        _ if node.is_error() || node.is_missing() => Reason::UnsupportedSyntax,
        "command" if starts_shell(node, source) => Reason::StartsOtherShell,
        _ if expands(node) => Reason::Dynamic,
        // The scanner knows this syntax, but not what the command does.
        "command"
        | "declaration_command"
        | "test_command"
        | "unset_command"
        | "variable_assignment"
        | "variable_assignments" => Reason::Other,
        _ => Reason::UnsupportedSyntax,
    }
}

/// Whether `command` runs a program that reads shell code.
fn starts_shell(command: Node<'_>, source: &str) -> bool {
    command
        .child_by_field_name("name")
        .and_then(|name| decode_literal_word(source[name.byte_range()].trim()))
        .is_some_and(|name| {
            matches!(
                program_name(basename(&name), ExecutableNames::HOST).as_ref(),
                "ash"
                    | "bash"
                    | "cmd"
                    | "csh"
                    | "dash"
                    | "fish"
                    | "ksh"
                    | "powershell"
                    | "pwsh"
                    | "sh"
                    | "ssh"
                    | "tcsh"
                    | "zsh"
            )
        })
}

/// Whether the shell fills in part of `node` when the line runs.
fn expands(node: Node<'_>) -> bool {
    super::heredoc::preorder(node).into_iter().any(|node| {
        matches!(
            node.kind(),
            "simple_expansion" | "expansion" | "command_substitution" | "process_substitution"
        )
    })
}

/// The parsed commands of the line, or of the code that [`started`] is about.
/// `source` is what the tree was parsed from: a copy of `command` that can
/// have redirects of a statement in another place.
pub(super) fn parts(root: Node<'_>, command: &str, source: &str) {
    checkpoint();
    let mut spelling = None;
    with(|report| spelling = report.commands.begin());
    let Some(spelling) = spelling else {
        return;
    };
    let mut parts: Vec<Node<'_>> = super::heredoc::preorder(root)
        .into_iter()
        .filter(|node| is_part(*node))
        .collect();
    parts.sort_by_key(|node| (node.start_byte(), std::cmp::Reverse(node.end_byte())));
    // An argv is one command. The parts below it are commands of `$( )`.
    let count = if spelling.argv { 1 } else { parts.len() };
    for &node in parts.get(..count).unwrap_or_default() {
        checkpoint();
        let mut text = part_text(node, command, source).trim();
        if spelling.input_tail {
            text = indirect::without_input_word(text);
        }
        let text = match text.strip_prefix(indirect::QUOTED_ARGV_TIME) {
            Some(rest) if spelling.quoted_time => format!("time{rest}"),
            _ => text.to_owned(),
        };
        let argv = argv::of(node, source);
        if !add(node.byte_range(), Command { text, argv }) {
            break;
        }
    }
}

/// Add a command of the code that the scan reads now, unless the report is
/// full.
fn add(place: std::ops::Range<usize>, command: Command) -> bool {
    let mut added = true;
    with(|report| {
        added = report.commands.add(place, command, &mut report.text_left);
        report.limited |= !added;
    });
    added
}

/// Follow `script` with `scan`: the code with the number `number` that the
/// command `node` of the scanned code starts. Its commands come after that one.
pub(super) fn started<T>(
    node: Node<'_>,
    number: usize,
    script: &Script,
    scan: impl FnOnce() -> T,
) -> T {
    let mut outer = None;
    with(|report| outer = Some(report.commands.enter(node.byte_range(), number, script)));
    let result = scan();
    if let Some(outer) = outer {
        with(|report| report.commands.leave(outer));
    }
    result
}

fn is_part(node: Node<'_>) -> bool {
    let parent = node.parent().map_or("", |parent| parent.kind());
    match node.kind() {
        "command" | "declaration_command" | "unset_command" | "test_command" => true,
        "variable_assignments" => true,
        // Any other assignment belongs to the command it is written before.
        "variable_assignment" => matches!(
            parent,
            "program" | "list" | "redirected_statement" | "subshell" | "do_group"
        ),
        // `> file` alone creates or empties a file.
        "redirected_statement" => node.child_by_field_name("body").is_none(),
        "file_redirect" => parent == "program",
        _ => false,
    }
}

/// `node` as written, with the redirects behind it.
fn part_text<'a>(node: Node<'_>, command: &'a str, source: &str) -> &'a str {
    let own = command.get(node.byte_range()).unwrap_or_default();
    // Redirects behind a list or pipeline belong to its last command.
    let Some((statement, body)) = scan::redirect_wrapper(node) else {
        return own;
    };
    if own != &source[node.byte_range()] && body == node {
        // The tree has the words of this statement in another order.
        return command.get(statement.byte_range()).unwrap_or(own);
    }
    let mut cursor = statement.walk();
    let plain = statement
        .children_by_field_name("redirect", &mut cursor)
        // The tree of a heredoc holds the commands piped behind it too.
        .all(|redirect| redirect.kind() == "file_redirect");
    if plain {
        let whole = node.start_byte()..statement.end_byte();
        command.get(whole).unwrap_or(own)
    } else {
        own
    }
}

/// The commands of a PowerShell line.
pub(super) fn commands(commands: impl Iterator<Item = Command>) {
    let mut new = false;
    with(|report| new = report.commands.begin().is_some());
    if new {
        // The scan starts no code of these commands, so their places are only
        // numbers.
        let _ = commands
            .enumerate()
            .all(|(index, command)| add(index..index, command));
    }
}

/// The scan followed `path`, absolute but as spelled, to `resolved`.
pub(super) fn leads_to(path: &Path, resolved: &Path) {
    checkpoint();
    if active() && resolved.as_os_str().len() > MAX_PATH {
        note(Reason::TooComplex, None);
        stop();
    }
    with(|report| {
        report.listed.remove(resolved);
        let spelled: PathBuf = path.components().collect();
        // What `link/..` names can't be said without the `..`.
        let plain = !spelled
            .components()
            .any(|component| component == Component::ParentDir);
        if plain && shown(&spelled) != shown(resolved) {
            report.spelled.insert(resolved.to_owned(), spelled);
        } else {
            report.spelled.remove(resolved);
        }
    });
}

/// The scan listed `folder` for a word with a wildcard, and will check
/// `paths`: the fixed start of the word, and matches that a link leads away.
pub(super) fn pattern(folder: &Path, paths: &[PathBuf]) {
    note_place(folder);
    with(|report| {
        for path in paths {
            if path.starts_with(folder) {
                report.listed.insert(path.clone(), folder.to_owned());
            } else {
                report.found_in(folder, path);
            }
        }
    });
}

/// The scan walked the tree `root`, which a command copies, and will check
/// `links`: the places that links in that tree lead to.
pub(super) fn links_below(root: &Path, links: &[PathBuf]) {
    // The line names `root` itself, so where it leads is no secret.
    if links.is_empty() || !active() || outside_allowance(root) || root.is_symlink() {
        return;
    }
    with(|report| links.iter().for_each(|link| report.found_in(root, link)));
}

/// The scan checks `path`, whose links are followed, for a command that
/// reads or writes it.
pub(super) fn place(path: &Path, operation: AccessOperation, kind: GrantKind) {
    checkpoint();
    note_place(path);
    if !active() {
        return;
    }
    let folder = kind == GrantKind::Subtree || is_folder(path);
    with(|report| report.place(path, operation, folder));
}

/// Whether `path` is a folder. A network folder that this thread may not touch
/// counts as one without a look.
fn is_folder(path: &Path) -> bool {
    outside_allowance(path) || path.is_dir()
}

/// The scan knows that an unreadable line names `path`, but not what for.
pub(super) fn unknown_use(path: &Path) {
    checkpoint();
    note_place(path);
    with(|report| {
        if report.unknown_uses.len() <= MAX_ENTRIES {
            report.unknown_uses.push(path.to_owned());
        }
    });
}

fn take_asks(asks: Vec<PermissionAsk>) {
    let targets: Vec<(AccessGrant, bool)> = asks
        .iter()
        .flat_map(|ask| &ask.targets)
        .map(|target| (target.clone(), is_folder(&target.path)))
        .collect();
    with(|report| {
        for (target, is_dir) in targets {
            if !report.has(&target.path) {
                let folder = is_dir || target.kind == GrantKind::Subtree;
                report.place(&target.path, target.operation, folder);
            }
        }
        for path in std::mem::take(&mut report.unknown_uses) {
            // The scanner takes a use it doesn't know for a write.
            if !report.has(&path) {
                let folder = is_folder(&path);
                report.place(&path, AccessOperation::Write, folder);
            }
        }
        let incomplete = asks
            .iter()
            .any(|ask| ask.unreadable || ask.reason.is_some());
        // A limit that ended the scan is the reason then, and the report
        // names it itself.
        if incomplete && report.unreadable.is_empty() && !report.limited {
            let reason = if !report.commands.read() {
                Reason::UnsupportedSyntax
            } else {
                Reason::Other
            };
            report.note(reason, None);
        }
    });
}

impl Collector {
    fn note(&mut self, reason: Reason, text: Option<&str>) {
        if self.quiet {
            return;
        }
        self.explained = true;
        let text = text.and_then(text_of_line).map(str::to_owned);
        let entry = Unreadable { reason, text };
        if self.unreadable.contains(&entry) {
            return;
        }
        // Keep one place free for the limit itself.
        let length = entry.text.as_ref().map_or(0, String::len);
        if self.unreadable.len() + 1 >= MAX_ENTRIES || length > self.text_left {
            self.limited = true;
            return;
        }
        self.text_left -= length;
        self.unreadable.push(entry);
    }

    /// The scan found `path` by reading the contents of `folder`.
    fn found_in(&mut self, folder: &Path, path: &Path) {
        if scan::within(folder, &self.project) {
            return;
        }
        self.listed.insert(path.to_owned(), folder.to_owned());
        if !scan::within(path, folder) {
            self.note(Reason::Dynamic, None);
        }
    }

    fn has(&self, path: &Path) -> bool {
        self.outside
            .iter()
            .chain(&self.inside)
            .any(|place| place.leads_to == path)
    }

    fn place(&mut self, path: &Path, operation: AccessOperation, folder: bool) {
        let (path, folder) = match self.listed.get(path) {
            Some(listed) => (listed.clone(), true),
            None => (path.to_owned(), folder),
        };
        let inside = scan::within(&path, &self.project);
        let spelled = self.spelled.get(&path).cloned();
        let spelled = spelled.unwrap_or_else(|| path.clone());
        let key = (spelled, path);
        let (list, limit) = if inside {
            (&mut self.inside, MAX_INSIDE)
        } else {
            (&mut self.outside, MAX_ENTRIES)
        };
        if let Some(index) = self.known.get(&key) {
            let known = &mut list[*index];
            known.folder |= folder;
            if operation == AccessOperation::Write {
                known.operation = operation;
            }
            return;
        }
        if list.len() >= limit {
            self.limited = true;
            return;
        }
        list.push(Place {
            path: key.0.clone(),
            leads_to: key.1.clone(),
            operation,
            folder,
        });
        self.known.insert(key, list.len() - 1);
    }

    fn report(mut self, shell: Shell, project: PathBuf, cwd: PathBuf) -> Report {
        // The part of the line that is to blame says more than the bare reason.
        let explained: Vec<Reason> = self
            .unreadable
            .iter()
            .filter(|part| part.text.is_some())
            .map(|part| part.reason)
            .collect();
        self.unreadable
            .retain(|part| part.text.is_some() || !explained.contains(&part.reason));
        if self.limited {
            self.unreadable.push(Unreadable {
                reason: Reason::Limit,
                text: None,
            });
        }
        for place in self.outside.iter_mut().chain(&mut self.inside) {
            place.path = shown(&place.path);
            place.leads_to = shown(&place.leads_to);
        }
        Report {
            shell,
            project: shown(&project),
            cwd: shown(&cwd),
            commands: self.commands.list(),
            outside: self.outside,
            inside: self.inside,
            unreadable: self.unreadable,
        }
    }
}

/// `path` without the `\\?\` that Windows puts before a path it has resolved.
fn shown(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        crate::windows_path::normalize_windows_path(path)
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}

/// Until this is dropped, scans on this thread see a Windows computer whose
/// only shell is `cmd.exe`.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn mock_windows_with_cmd_only() -> impl Drop {
    crate::windows_shell::mxc::test_host::with_cmd_only()
}

#[cfg(test)]
mod tests;
