//! Links that a line creates before it uses them.
//!
//! The scan resolves a path through the symlinks that exist when it reads
//! the line, but in `ln -s .. up && x > up/../w` the link appears only when
//! the line runs, and the kernel follows it. So a line that creates links
//! is followed as well: a link applies to the paths of the commands after
//! the one that makes it, in the order bash runs them. Where the line may
//! come back to an earlier path after the link exists (a loop, a function,
//! a job started with `&`, a pipeline stage, nested code), or the command
//! that makes it may run after later ones, the link applies to the whole
//! line instead, and the path is read both with and without it: the line
//! is read again until the links it sees settle, the first pass without
//! such links and the later ones with them, and every pass's asks count. A
//! link whose place the scan can't tell makes every path in the line
//! unknown, and one whose target it can't tell makes the paths through it
//! unknown.
//!
//! Commands that may create symlinks anywhere below a folder (see
//! `link_regions`) make the paths below that folder unknown from the command
//! on, or in the whole line when a loop, a function or nested code may run
//! an earlier path after it.
//!
//! The links live in a thread-local because path resolution sits under every
//! helper that reads a word, and none of them takes the scan's state. It is
//! set only while [`scan_line`] runs.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use super::path_resolution::{resolve_with_created, Created, CreatedLink, Region as RegionRoot};

#[derive(Clone, Default, PartialEq, Eq)]
struct Links {
    links: Vec<Link>,
    /// A link is made where the scan can't tell.
    anywhere: bool,
    /// Folders where a command (an archive extraction, a git checkout, a
    /// recursive copy) may create any symlinks it likes.
    regions: Vec<Region>,
}

#[derive(Clone, PartialEq, Eq)]
struct Link {
    link: CreatedLink,
    /// Which paths of the line the link applies to.
    order: Order,
}

#[derive(Clone, PartialEq, Eq)]
struct Region {
    /// The folder (a physical path) and whether it may itself become a
    /// link; `None` for anywhere.
    root: Option<RegionRoot>,
    /// Which paths of the line the region applies to.
    order: Order,
}

/// Which paths of a line a link or region applies to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Order {
    /// The paths of the commands the scan reads after the one that makes
    /// it.
    After,
    /// Every path: a path written before the command may run after it (the
    /// command is in a loop or a function body, or in code another command
    /// runs), or the command after a path written later. From the second
    /// pass on; the first reads the line without it.
    WholeLine,
    /// The paths of the commands that start at or after this byte of the
    /// line: the command runs while bash expands the words or redirects of
    /// an enclosing command starting there (a command substitution, a
    /// here-string or heredoc, an assignment before the command), which is
    /// before that command uses any of its paths.
    From(usize),
}

impl Order {
    /// Whether a link applies to a path checked at `position` (see
    /// [`at`]); `found` tells whether this pass has seen it made, else it
    /// is one the pass assumes.
    fn applies(self, found: bool, position: Option<usize>) -> bool {
        match self {
            Order::After => found,
            Order::WholeLine => !found,
            Order::From(start) => position.is_none_or(|position| position >= start),
        }
    }

    /// [`Order::applies`] for a region, which applies from the command that
    /// makes it on, also in the pass that finds it, whatever its order.
    fn region_applies(self, found: bool, position: Option<usize>) -> bool {
        match self {
            Order::After => found,
            Order::WholeLine => true,
            Order::From(_) => self.applies(found, position),
        }
    }
}

impl Links {
    fn is_empty(&self) -> bool {
        self.links.is_empty() && !self.anywhere && self.regions.is_empty()
    }
}

struct State {
    /// The links this pass treats as existing.
    assumed: Links,
    /// The links this pass has seen the line create.
    found: Links,
    /// The start byte of the command whose paths the scan is checking;
    /// `None` when it can't tell, and then every [`Order::From`] link
    /// applies.
    position: Option<usize>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Passes after which a line whose links keep changing is unknown: a link
/// made inside a folder that another created link leads to moves once the
/// first link is known.
const MAX_PASSES: usize = 4;

/// Runs `scan` until the links it sees the line create are the ones it
/// assumed, and returns every pass's result, joined with `merge(later,
/// earlier)`: a pass without the links that apply to the whole line reads
/// the paths that run before them, so its asks count too. `unknown()` when
/// the links don't settle.
pub(super) fn scan_line<T>(
    scan: impl Fn() -> T,
    unknown: impl FnOnce() -> T,
    merge: impl Fn(T, T) -> T,
) -> T {
    let mut assumed = Links::default();
    let mut earlier: Option<T> = None;
    for _ in 0..MAX_PASSES {
        let (result, found) = with_state(assumed.clone(), &scan);
        let result = match earlier.take() {
            Some(earlier) => merge(result, earlier),
            None => result,
        };
        if found == assumed {
            return result;
        }
        earlier = Some(result);
        assumed = found;
    }
    super::scan_report::note(super::scan_report::Reason::TooComplex, None);
    unknown()
}

fn with_state<T>(assumed: Links, scan: &impl Fn() -> T) -> (T, Links) {
    /// Puts back the state of an enclosing scan, also when `scan` panics.
    struct Restore(Option<State>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            STATE.with(|state| *state.borrow_mut() = previous);
        }
    }
    let previous = STATE.with(|state| {
        state.borrow_mut().replace(State {
            assumed,
            found: Links::default(),
            position: None,
        })
    });
    let restore = Restore(previous);
    let result = scan();
    let found = STATE.with(|state| {
        state
            .borrow_mut()
            .as_mut()
            .map(|state| std::mem::take(&mut state.found))
            .unwrap_or_default()
    });
    drop(restore);
    (result, found)
}

/// Whether the line creates links, so a pattern's matches can't be listed
/// from the folder as it is now.
pub(super) fn active() -> bool {
    STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .is_some_and(|state| !state.assumed.is_empty() || !state.found.regions.is_empty())
    })
}

/// How a path resolves once the line's links exist.
pub(super) enum Resolved {
    /// The line creates no links; resolve the path as usual.
    Unaffected,
    Through(PathBuf),
    Unknown,
}

/// The links and regions that apply to the paths the scan is checking now,
/// and whether a link is made where the scan can't tell.
fn applicable(state: &State) -> (Vec<CreatedLink>, Vec<&Region>, bool) {
    let assumed = &state.assumed;
    let position = state.position;
    // A region applies from the command that makes it on, and from the
    // start of the line when the line may come back to it.
    let regions: Vec<&Region> = assumed
        .regions
        .iter()
        .filter(|region| region.order.region_applies(false, position))
        .chain(
            state
                .found
                .regions
                .iter()
                .filter(|region| region.order.region_applies(true, position)),
        )
        .collect();
    // A link applies from the command that makes it on, in the order
    // the line runs; one that may run out of that order applies to the
    // whole line from the second pass on (the first reads the line
    // without it).
    let links: Vec<CreatedLink> = assumed
        .links
        .iter()
        .filter(|link| link.order.applies(false, position))
        .chain(
            state
                .found
                .links
                .iter()
                .filter(|link| link.order.applies(true, position)),
        )
        .map(|link| link.link.clone())
        .collect();
    // A link whose place can't be told counts for the whole line.
    let anywhere = assumed.anywhere || state.found.anywhere;
    (links, regions, anywhere)
}

pub(super) fn resolve(path: &Path) -> Resolved {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(state) = state.as_ref() else {
            return Resolved::Unaffected;
        };
        let (links, regions, anywhere) = applicable(state);
        if links.is_empty() && !anywhere && regions.is_empty() {
            return Resolved::Unaffected;
        }
        if anywhere {
            return Resolved::Unknown;
        }
        let mut roots: Vec<RegionRoot> = Vec::new();
        for region in regions {
            match &region.root {
                Some(root) => roots.push(root.clone()),
                None => return Resolved::Unknown,
            }
        }
        match resolve_with_created(path, &links, &roots) {
            Created::Resolved(path) => Resolved::Through(path),
            Created::Unknown | Created::Failed => Resolved::Unknown,
        }
    })
}

/// The per-process folder that `path` leads into once the line's links
/// exist, and the part of the path that is left there. Regions don't count:
/// a link the scan can't see can hide such a folder, but the path may still
/// lead there.
pub(super) fn process_place(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let links = STATE.with(|state| {
        let state = state.borrow();
        state
            .as_ref()
            .map_or_else(Vec::new, |state| applicable(state).0)
    });
    super::path_resolution::process_place(path, &links)
}

/// Notes the links the command `head args…` makes when run in `cwd`.
/// `order` tells which paths of the line they apply to; `settled` whether
/// a name (given in its spellings) is on disk when the command runs as it
/// is now.
pub(super) fn record(
    head: &str,
    args: &[&str],
    cwd: Option<&Path>,
    order: Order,
    settled: Settled<'_>,
) {
    let created = links(head, args, cwd, settled);
    let regions = super::link_regions::regions(head, args, cwd);
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return;
        };
        match created {
            None => state.found.anywhere = true,
            Some(links) => {
                for link in links {
                    let link = Link { link, order };
                    if !state.found.links.contains(&link) {
                        state.found.links.push(link);
                    }
                }
            }
        }
        let roots = match regions {
            Some(roots) => roots.into_iter().map(Some).collect(),
            None => vec![None],
        };
        for root in roots {
            let region = Region { root, order };
            if !state.found.regions.contains(&region) {
                state.found.regions.push(region);
            }
        }
    })
}

/// Notes that the scan now checks the paths of a command starting at byte
/// `position` of the line, or, with `None`, paths whose moment it can't
/// place (see [`Order::From`]).
pub(super) fn at(position: Option<usize>) {
    super::scan_report::checkpoint();
    STATE.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.position = position;
        }
    })
}

/// Where the links the command `node` makes start to apply, when bash runs
/// it while expanding the words or redirects of an enclosing command: in a
/// command substitution or backticks in its words or in an assignment
/// before it, or in a here-string, heredoc or redirect target of the
/// statement. Bash expands all of a command's words before it opens its
/// redirects or runs it, so the links exist for every path of the
/// outermost such command, which starts at the returned byte.
pub(super) fn expansion_owner(node: tree_sitter::Node<'_>) -> Option<usize> {
    let mut owner = None;
    let mut child = node;
    while let Some(parent) = child.parent() {
        match parent.kind() {
            "command" => owner = Some(parent.start_byte()),
            "redirected_statement"
                if parent
                    .child_by_field_name("body")
                    .is_none_or(|body| body.id() != child.id()) =>
            {
                owner = Some(parent.start_byte());
            }
            _ => {}
        }
        child = parent;
    }
    owner
}

/// The links `head args…` makes when run in `cwd` (see [`record`]).
/// Whether a name, given in its spellings, is on disk when a command runs
/// as it is now (see `line_order`).
pub(super) type Settled<'a> = &'a dyn Fn(&[&Path]) -> bool;

fn links(
    head: &str,
    args: &[&str],
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> Option<Vec<CreatedLink>> {
    match head {
        "ln" => ln_links(args, cwd, settled),
        // `link FILE1 FILE2` makes the hard link FILE2, always at that name.
        "link" => {
            let mut words = vec!["-T", "--"];
            words.extend(args.iter().filter(|arg| **arg != "--"));
            ln_links(&words, cwd, settled)
        }
        "cmake" => cmake_links(args, cwd, settled),
        "cp" => cp_links(args, cwd, settled),
        _ => Some(Vec::new()),
    }
}

/// `cmake -E create_symlink OLD NEW` and `create_hardlink OLD NEW` make the
/// link NEW, at that name.
fn cmake_links(
    args: &[&str],
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> Option<Vec<CreatedLink>> {
    let words = literal_words(args)?;
    let Some(at) = words.iter().position(|word| word == "-E") else {
        return Some(Vec::new());
    };
    let option = match words.get(at + 1).map(String::as_str) {
        Some("create_symlink") => "-sT",
        Some("create_hardlink") => "-T",
        _ => return Some(Vec::new()),
    };
    let mut ln = vec![option.to_owned(), "--".to_owned()];
    ln.extend(words[at + 2..].iter().cloned());
    let ln: Vec<String> = ln.iter().map(|word| super::indirect::quote(word)).collect();
    let ln: Vec<&str> = ln.iter().map(String::as_str).collect();
    ln_links(&ln, cwd, settled)
}

/// The words of a command as bash passes them; `None` when one has an
/// expansion, which may give any number of words.
fn literal_words(args: &[&str]) -> Option<Vec<String>> {
    args.iter()
        .map(|arg| crate::bash_parse::decode_literal_word(arg))
        .collect()
}

/// The links `ln` makes, `None` when the scan can't tell where. GNU and
/// BSD `ln` read the same options for these forms: `ln [opts] target`,
/// `ln [opts] target name`, `ln [opts] target… folder` and
/// `ln [opts] -t folder target…`.
fn ln_links(args: &[&str], cwd: Option<&Path>, settled: Settled<'_>) -> Option<Vec<CreatedLink>> {
    let ln = parse_ln(args)?;
    // A symbolic link's relative target is read from the link's folder;
    // a hard link, or `-r`, names its file from the working directory. A
    // hard link to a symlink is a copy of that symlink where GNU `ln` (and
    // BSD `ln -P`) makes it, and its relative target then reads from the
    // new folder; the scan doesn't follow such a link.
    let target = |text: &str| {
        if ln.symbolic && !ln.relative {
            Some(PathBuf::from(text))
        } else if !ln.symbolic && !ln.logical && may_be_symlink(text, cwd) {
            None
        } else {
            super::scan::joined_path(text, cwd)
        }
    };
    let names = placements(
        &ln.operands,
        ln.folder.as_deref(),
        ln.no_target_directory,
        ln.no_dereference,
        settled,
        cwd,
    )?;
    names
        .into_iter()
        .map(|(location, source)| Some((location, target(source))))
        .collect()
}

/// An `ln` call, read the way GNU and BSD `ln` both read it.
struct Ln {
    symbolic: bool,
    logical: bool,
    relative: bool,
    no_target_directory: bool,
    no_dereference: bool,
    /// The `-t` folder.
    folder: Option<String>,
    operands: Vec<String>,
}

/// `None` when the scan can't tell how `ln` reads `args`.
fn parse_ln(args: &[&str]) -> Option<Ln> {
    let words = literal_words(args)?;
    let mut symbolic = false;
    let mut logical = false;
    let mut relative = false;
    let mut no_target_directory = false;
    let mut no_dereference = false;
    let mut folder = None;
    let mut operands: Vec<String> = Vec::new();
    let mut options = true;
    let mut ended = false;
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        if ended {
            operands.push(word);
            continue;
        }
        if word.starts_with('-') && word.len() > 1 {
            // GNU reads an option (or `--`) after an operand, BSD reads a
            // file name, and the two put the link in different places.
            if !options {
                return None;
            }
            if word == "--" {
                ended = true;
                continue;
            }
            if let Some(long) = word.strip_prefix("--") {
                // GNU `ln` reads any unambiguous abbreviation of a long
                // option (`--no-t`, `--target=dir`).
                let (name, value) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (long, None),
                };
                match (super::copy_options::long_option("ln", name)?, value) {
                    ("target-directory", Some(value)) => folder = Some(value.to_owned()),
                    ("suffix" | "backup", Some(_)) => {}
                    (_, Some(_)) => return None,
                    (name, None) => match name {
                        "symbolic" => symbolic = true,
                        "relative" => relative = true,
                        "no-target-directory" => no_target_directory = true,
                        "no-dereference" => no_dereference = true,
                        "target-directory" => folder = Some(words.next()?),
                        "suffix" => {
                            words.next()?;
                        }
                        "logical" => logical = true,
                        "physical" => logical = false,
                        "force" | "interactive" | "verbose" | "backup" | "directory" => {}
                        _ => return None,
                    },
                }
                continue;
            }
            for (index, flag) in word.char_indices().skip(1) {
                match flag {
                    's' => symbolic = true,
                    'r' => relative = true,
                    'T' => no_target_directory = true,
                    'L' => logical = true,
                    'P' => logical = false,
                    'f' | 'i' | 'v' | 'b' | 'F' | 'd' | 'w' => {}
                    'n' | 'h' => no_dereference = true,
                    't' | 'S' => {
                        let rest = &word[index + 1..];
                        let value = if rest.is_empty() {
                            words.next()?
                        } else {
                            rest.to_owned()
                        };
                        if flag == 't' {
                            folder = Some(value);
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            continue;
        }
        options = false;
        operands.push(word);
    }
    Some(Ln {
        symbolic,
        logical,
        relative,
        no_target_directory,
        no_dereference,
        folder,
        operands,
    })
}

/// What an `ln`-like command (`ln`, `link`, `cmake -E create_symlink` or
/// `create_hardlink`) writes and reads, for the folder check: every place
/// it may put a link, and the files a hard link reads (as written). A
/// symbolic link's target is only text and isn't checked. `None` when the
/// scan can't tell how the command reads its words.
pub(super) fn link_paths(
    head: &str,
    args: &[&str],
    cwd: Option<&Path>,
) -> Option<(Vec<PathBuf>, Vec<String>)> {
    let ln = match head {
        "ln" => parse_ln(args)?,
        "link" => {
            let mut words = vec!["-T", "--"];
            words.extend(args.iter().filter(|arg| **arg != "--"));
            parse_ln(&words)?
        }
        _ => return Some((Vec::new(), Vec::new())),
    };
    let mut locations: Vec<PathBuf> = placements(
        &ln.operands,
        ln.folder.as_deref(),
        ln.no_target_directory,
        ln.no_dereference,
        &|_| true,
        cwd,
    )?
    .into_iter()
    .map(|(location, _)| location)
    .collect();
    // With two operands the link goes into the second one when that is a
    // folder (or a link to one) by the time `ln` runs, which a command
    // before it may change: check that place too, as the folder on disk
    // leads now (a link this command makes there doesn't count).
    if let (None, [source, name], false) =
        (&ln.folder, ln.operands.as_slice(), ln.no_target_directory)
    {
        // A source such as `..` has no name to put in a folder, and `ln`
        // refuses to make one there.
        if let Some(file) = Path::new(source).file_name() {
            let joined = super::scan::joined_path(name, cwd)?;
            let parent = super::scan::resolve_physical(joined.parent()?)?;
            let itself = parent.join(joined.file_name()?);
            locations.push(super::scan::resolve_on_disk(&itself).join(file));
        }
    }
    let reads = if ln.symbolic {
        Vec::new()
    } else {
        let sources: &[String] = match (&ln.folder, ln.operands.as_slice()) {
            (None, [source]) => std::slice::from_ref(source),
            (None, [sources @ .., _]) => sources,
            (_, sources) => sources,
        };
        sources.to_vec()
    };
    Some((locations, reads))
}

/// The words of `ln`, as written, whose place the folder check needs. The
/// source of a symbolic link is only text. All words if the scan can't tell
/// how `ln` reads them.
pub(super) fn checked_ln_words(args: &[&str]) -> Vec<String> {
    let all = || args.iter().map(|&raw| raw.to_owned()).collect();
    let words: Vec<_> = args
        .iter()
        .map(|&raw| {
            let option =
                crate::bash_parse::decode_literal_word(raw).filter(|word| word.starts_with('-'));
            Some(option.unwrap_or_else(|| raw.to_owned()))
        })
        .collect();
    let Some(readings) = super::copy_options::readings("ln", &words) else {
        return all();
    };
    let mut checked = Vec::new();
    for reading in &readings {
        if !reading.has(&["-s", "--symbolic"]) {
            return all();
        }
        checked.extend(match (&reading.folder, reading.operands.as_slice()) {
            (Some(folder), _) => folder.clone(),
            (None, [_, .., name]) => name.clone(),
            _ => None,
        });
    }
    checked
}

/// Known writes when link placement needs a source name that isn't literal.
/// A symbolic link's source is text; a hard link changes its source inode.
pub(super) fn link_paths_for_refusal(head: &str, args: &[&str]) -> Vec<PathBuf> {
    use super::scan::{literal_path_target, PathArgTarget};

    let words: Vec<_> = args
        .iter()
        .map(|raw| crate::bash_parse::decode_literal_word(raw))
        .collect();
    if words.iter().all(Option::is_some) {
        return Vec::new();
    }
    let resolved = |text: &str| match literal_path_target(text, None) {
        PathArgTarget::Path(path) => Some(path),
        _ => None,
    };
    let mut paths = Vec::new();
    if head == "link" {
        let operands: Vec<_> = words
            .iter()
            .filter(|word| word.as_deref() != Some("--"))
            .collect();
        if let [source, name] = operands.as_slice() {
            paths.extend(source.as_deref().and_then(resolved));
            paths.extend(name.as_deref().and_then(absolute_link_name));
        }
    } else if let Some(readings) = super::copy_options::readings(head, &words) {
        for reading in &readings {
            let sources = match (&reading.folder, reading.operands.as_slice()) {
                (Some(folder), sources) => {
                    paths.extend(folder.as_deref().and_then(resolved));
                    sources
                }
                (None, [sources @ .., name]) if !sources.is_empty() => {
                    if let Some(name) = name.as_deref().and_then(absolute_link_name) {
                        if !reading.has(&[
                            "-T",
                            "--no-target-directory",
                            "-n",
                            "-h",
                            "--no-dereference",
                        ]) {
                            // The destination may be a directory, but its new
                            // child's name is not needed to check the directory.
                            if name.is_dir() {
                                paths.push(super::scan::resolve_on_disk(&name));
                            }
                        }
                        paths.push(name);
                    }
                    sources
                }
                (None, sources) => sources,
            };
            if !reading.has(&["-s", "--symbolic"]) {
                paths.extend(
                    sources
                        .iter()
                        .flatten()
                        .filter_map(|source| resolved(source)),
                );
            }
        }
    }
    paths
}

/// Resolve the directory containing the link without following the last name.
fn absolute_link_name(text: &str) -> Option<PathBuf> {
    let native;
    let text = match super::msys_path::to_native(text) {
        super::msys_path::Native::Same => text,
        super::msys_path::Native::Mapped(path) => {
            native = path;
            &native
        }
        super::msys_path::Native::Unknown => return None,
    };
    let path = super::scan::joined_path(text, None)?;
    if super::msys_path::leaves_root(&path) {
        return None;
    }
    let Some(name) = path.file_name() else {
        // A root is already a directory; there is no final link name to
        // resolve separately from the destination folder.
        return Some(super::scan::resolve_on_disk(&path));
    };
    Some(super::scan::resolve_physical(path.parent()?)?.join(name))
}

/// The links `cp -s` (symbolic) or `cp -l` (hard) makes; none for another
/// copy. Their targets aren't followed: with `-r` the copy is a tree of
/// links, so every path into it is unknown. Only a literal option word asks
/// for links; a word with an expansion or a pattern counts as a file name,
/// and makes the links' place unknown when there are links. Where the GNU
/// and BSD readings of the words (see `copy_options`) put them in
/// different places, their place is unknown too. Words the scan can't read
/// as options give none here: `link_regions` makes every later path
/// unknown for them.
fn cp_links(args: &[&str], cwd: Option<&Path>, settled: Settled<'_>) -> Option<Vec<CreatedLink>> {
    let words: Vec<Option<String>> = args
        .iter()
        .map(|arg| crate::bash_parse::decode_literal_word(arg))
        .collect();
    let Some(readings) = super::copy_options::readings("cp", &words) else {
        return Some(Vec::new());
    };
    let links = |reading: &super::copy_options::Reading| {
        reading.has(&["-s", "-l", "--symbolic-link", "--link"])
    };
    if !readings.iter().any(links) {
        return Some(Vec::new());
    }
    let no_target_directory =
        |reading: &super::copy_options::Reading| reading.has(&["-T", "--no-target-directory"]);
    let first = &readings[0];
    if words.iter().any(Option::is_none)
        || readings.iter().any(|reading| {
            !links(reading)
                || reading.operands != first.operands
                || reading.folder != first.folder
                || no_target_directory(reading) != no_target_directory(first)
        })
    {
        return None;
    }
    let operands: Vec<String> = first.operands.iter().flatten().cloned().collect();
    let folder = first.folder.clone().flatten();
    let names = placements(
        &operands,
        folder.as_deref(),
        no_target_directory(first),
        false,
        settled,
        cwd,
    )?;
    Some(
        names
            .into_iter()
            .map(|(location, _)| (location, None))
            .collect(),
    )
}

/// Where `ln` or `cp` puts each new name, with the operand it comes from:
/// in `folder` (`-t`), in the last operand when it is a folder (or there
/// are several sources), else at the last operand itself; a single operand
/// goes into the working directory. With `no_dereference` (`ln -n`), a
/// last operand that is a symlink is replaced rather than entered. `None`
/// when the scan can't tell: among others when a command run before may
/// change what the last of two operands is (see [`Settled`]).
fn placements<'a>(
    operands: &'a [String],
    folder: Option<&str>,
    no_target_directory: bool,
    no_dereference: bool,
    settled: Settled<'_>,
    cwd: Option<&Path>,
) -> Option<Vec<(PathBuf, &'a str)>> {
    let into = |folder: &str, source: &'a str| {
        let name = Path::new(source).file_name()?;
        let folder = super::scan::resolve_physical(&super::scan::joined_path(folder, cwd)?)?;
        Some((folder.join(name), source))
    };
    match (folder, operands) {
        (Some(folder), sources) => sources.iter().map(|source| into(folder, source)).collect(),
        (None, []) => Some(Vec::new()),
        (None, [source]) => Some(vec![into(".", source)?]),
        (None, [source, name]) => {
            let joined = super::scan::joined_path(name, cwd)?;
            let parent = super::scan::resolve_physical(joined.parent()?)?;
            let itself = parent.join(joined.file_name()?);
            // Whether the name is a folder (or a link to one) when the
            // command runs decides where the link goes. A command run
            // before it may remove, rename or create that name, and the
            // line may make a link there itself; the scan reads neither.
            if !no_target_directory && !settled(&[&itself, &super::normalize_path(&joined)]) {
                return None;
            }
            let replaced = no_dereference
                && itself
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_symlink());
            // Whether the name is a folder now, on disk: in a later pass the
            // link this command makes is among the assumed ones, and must
            // not decide where it goes itself.
            let is_folder = itself.is_dir();
            if is_folder && !no_target_directory && !replaced {
                Some(vec![into(name, source)?])
            } else {
                Some(vec![(itself, source.as_str())])
            }
        }
        (None, [sources @ .., folder]) => {
            sources.iter().map(|source| into(folder, source)).collect()
        }
    }
}

/// Whether the operand `text` (read from `cwd`) may name a symlink when the
/// command runs: it is one now, or a link the line makes, or below a folder
/// where the line may make links, or the scan can't place it.
pub(super) fn may_be_symlink(text: &str, cwd: Option<&Path>) -> bool {
    let Some(joined) = super::scan::joined_path(text, cwd) else {
        return true;
    };
    let (Some(parent), Some(name)) = (joined.parent(), joined.file_name()) else {
        return true;
    };
    // Whether the name is a symlink on disk, in the folder it is in.
    let on_disk = |parent: &Path| {
        parent
            .join(name)
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_symlink())
    };
    match (resolve(&joined), resolve(parent)) {
        (Resolved::Unaffected, _) => {
            super::scan::resolve_physical(parent).is_none_or(|parent| on_disk(&parent))
        }
        // A link the line makes leads somewhere else than the name itself.
        (Resolved::Through(itself), Resolved::Through(parent)) => {
            itself != parent.join(name) || on_disk(&parent)
        }
        _ => true,
    }
}

/// Whether the folder the operand `text` (read from `cwd`) names may hold
/// links the line made before the command the scan is at: a link or
/// region that applies there lies below it, or the place of one can't be
/// told. A folder the line itself creates and fills (`mkdir -p x && ln -s
/// ../.. x/up`) is no folder on disk when the scan reads the line, so
/// moving it must be decided from these.
pub(super) fn holds_links(text: &str, cwd: Option<&Path>) -> bool {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(state) = state.as_ref() else {
            return false;
        };
        let (links, regions, anywhere) = applicable(state);
        if links.is_empty() && regions.is_empty() && !anywhere {
            return false;
        }
        if anywhere {
            return true;
        }
        let Some(folder) = super::scan::joined_path(text, cwd)
            .and_then(|joined| super::scan::resolve_physical(&joined))
        else {
            return true;
        };
        let below = |place: &Path| {
            super::path_resolution::path_starts_with(
                place,
                &folder,
                super::path_resolution::FOLD_CASE,
            ) && !super::path_resolution::same_path(place, &folder)
        };
        links.iter().any(|(location, _)| below(location))
            || regions.iter().any(|region| match &region.root {
                Some((root, _)) => below(root) || super::path_resolution::same_path(root, &folder),
                None => true,
            })
    })
}
