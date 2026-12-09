//! Links that a line creates before it uses them.
//!
//! The scan resolves a path through the symlinks that exist when it reads
//! the line, but in `ln -s .. up && x > up/../w` the link appears only when
//! the line runs, and the kernel follows it. So a line that creates links
//! is read again: the first pass notes each link `ln` (or `cp -s`, `cp -l`)
//! makes and where, and the next pass resolves every path as if those links
//! already existed. That holds for paths written before the command too,
//! since a loop or a function may run them after it. A link whose place the
//! scan can't tell makes every path in the line unknown, and one whose
//! target it can't tell makes the paths through it unknown.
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

use super::path_resolution::{resolve_with_created, Created, CreatedLink};

#[derive(Clone, Default, PartialEq, Eq)]
struct Links {
    links: Vec<CreatedLink>,
    /// A link is made where the scan can't tell.
    anywhere: bool,
    /// Folders where a command (an archive extraction, a git checkout, a
    /// recursive copy) may create any symlinks it likes.
    regions: Vec<Region>,
}

#[derive(Clone, PartialEq, Eq)]
struct Region {
    /// The folder (a physical path), `None` for anywhere.
    root: Option<PathBuf>,
    /// Whether a path written before the command may run after it: the
    /// command is in a loop or a function body, or in code another command
    /// runs. Otherwise only paths after it in the line are affected.
    whole_line: bool,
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
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Passes after which a line whose links keep changing is unknown: a link
/// made inside a folder that another created link leads to moves once the
/// first link is known.
const MAX_PASSES: usize = 4;

/// Runs `scan` until the links it sees the line create are the ones it
/// assumed, and returns that pass's result; `unknown()` when they don't
/// settle.
pub(super) fn scan_line<T>(scan: impl Fn() -> T, unknown: impl FnOnce() -> T) -> T {
    let mut assumed = Links::default();
    for _ in 0..MAX_PASSES {
        let (result, found) = with_state(assumed.clone(), &scan);
        if found == assumed {
            return result;
        }
        assumed = found;
    }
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

pub(super) fn resolve(path: &Path) -> Resolved {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(state) = state.as_ref() else {
            return Resolved::Unaffected;
        };
        let links = &state.assumed;
        // A region applies from the command that makes it on, and from the
        // start of the line when the line may come back to it.
        let regions: Vec<&Region> = links
            .regions
            .iter()
            .filter(|region| region.whole_line)
            .chain(&state.found.regions)
            .collect();
        if links.links.is_empty() && !links.anywhere && regions.is_empty() {
            return Resolved::Unaffected;
        }
        if links.anywhere {
            return Resolved::Unknown;
        }
        let mut roots = Vec::new();
        for region in regions {
            match &region.root {
                Some(root) => roots.push(root.clone()),
                None => return Resolved::Unknown,
            }
        }
        match resolve_with_created(path, &links.links, &roots) {
            Created::Resolved(path) => Resolved::Through(path),
            Created::Unknown | Created::Failed => Resolved::Unknown,
        }
    })
}

/// Notes the links the command `head args…` makes when run in `cwd`.
/// `whole_line` tells whether a path written before it may run after it.
pub(super) fn record(head: &str, args: &[&str], cwd: Option<&Path>, whole_line: bool) {
    let created = match head {
        "ln" => ln_links(args, cwd),
        "cp" => cp_links(args, cwd),
        _ => Some(Vec::new()),
    };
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
            let region = Region { root, whole_line };
            if !state.found.regions.contains(&region) {
                state.found.regions.push(region);
            }
        }
    })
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
fn ln_links(args: &[&str], cwd: Option<&Path>) -> Option<Vec<CreatedLink>> {
    let words = literal_words(args)?;
    let mut symbolic = false;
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
                match long.split_once('=') {
                    Some(("target-directory", value)) => folder = Some(value.to_owned()),
                    Some(("suffix" | "backup", _)) => {}
                    Some(_) => return None,
                    None => match long {
                        "symbolic" => symbolic = true,
                        "relative" => relative = true,
                        "no-target-directory" => no_target_directory = true,
                        "no-dereference" => no_dereference = true,
                        "target-directory" => folder = Some(words.next()?),
                        "suffix" => {
                            words.next()?;
                        }
                        "force" | "interactive" | "verbose" | "backup" | "logical" | "physical"
                        | "directory" => {}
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
                    'f' | 'i' | 'v' | 'b' | 'F' | 'd' | 'L' | 'P' | 'w' => {}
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
    // A symbolic link's relative target is read from the link's folder;
    // a hard link, or `-r`, names its file from the working directory.
    let target = |text: &str| {
        if symbolic && !relative {
            Some(PathBuf::from(text))
        } else {
            super::scan::joined_path(text, cwd)
        }
    };
    let names = placements(
        &operands,
        folder.as_deref(),
        no_target_directory,
        no_dereference,
        cwd,
    )?;
    names
        .into_iter()
        .map(|(location, source)| Some((location, target(source))))
        .collect()
}

/// The links `cp -s` (symbolic) or `cp -l` (hard) makes; none for another
/// copy. Their targets aren't followed: with `-r` the copy is a tree of
/// links, so every path into it is unknown. Only a literal option word asks
/// for links; a word with an expansion or a pattern counts as a file name,
/// and makes the links' place unknown when there are links.
fn cp_links(args: &[&str], cwd: Option<&Path>) -> Option<Vec<CreatedLink>> {
    let mut links = false;
    let mut no_target_directory = false;
    let mut folder = None;
    let mut operands: Vec<String> = Vec::new();
    let mut options = true;
    let mut ended = false;
    // An option word after an operand: GNU reads it as an option and BSD
    // as a file name, so where the links go depends on the system.
    let mut late_option = false;
    // A word whose text the scan can't tell.
    let mut unknown = false;
    let mut words = args
        .iter()
        .map(|arg| crate::bash_parse::decode_literal_word(arg));
    while let Some(word) = words.next() {
        let Some(word) = word else {
            unknown = true;
            options = false;
            continue;
        };
        if ended {
            operands.push(word);
            continue;
        }
        if word.starts_with('-') && word.len() > 1 {
            if word == "--" {
                ended = true;
                continue;
            }
            late_option |= !options;
            if let Some(long) = word.strip_prefix("--") {
                match long.split_once('=') {
                    Some(("target-directory", dir)) => folder = Some(dir.to_owned()),
                    Some(_) => {}
                    None => match long {
                        "symbolic-link" | "link" => links = true,
                        "no-target-directory" => no_target_directory = true,
                        "target-directory" => folder = option_value(&mut words, &mut unknown),
                        "suffix" => {
                            option_value(&mut words, &mut unknown);
                        }
                        _ => {}
                    },
                }
                continue;
            }
            for (index, flag) in word.char_indices().skip(1) {
                match flag {
                    's' | 'l' => links = true,
                    'T' => no_target_directory = true,
                    't' | 'S' => {
                        let rest = &word[index + 1..];
                        let given = if rest.is_empty() {
                            option_value(&mut words, &mut unknown)
                        } else {
                            Some(rest.to_owned())
                        };
                        if flag == 't' {
                            folder = given;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            continue;
        }
        options = false;
        operands.push(word);
    }
    if !links {
        return Some(Vec::new());
    }
    if late_option || unknown {
        return None;
    }
    let names = placements(
        &operands,
        folder.as_deref(),
        no_target_directory,
        false,
        cwd,
    )?;
    Some(
        names
            .into_iter()
            .map(|(location, _)| (location, None))
            .collect(),
    )
}

/// The value word after an option such as `-t`; `unknown` is set when it
/// is missing or not literal.
fn option_value(
    words: &mut dyn Iterator<Item = Option<String>>,
    unknown: &mut bool,
) -> Option<String> {
    let value = words.next().flatten();
    *unknown |= value.is_none();
    value
}

/// Where `ln` or `cp` puts each new name, with the operand it comes from:
/// in `folder` (`-t`), in the last operand when it is a folder (or there
/// are several sources), else at the last operand itself; a single operand
/// goes into the working directory. With `no_dereference` (`ln -n`), a
/// last operand that is a symlink is replaced rather than entered. `None`
/// when the scan can't tell.
fn placements<'a>(
    operands: &'a [String],
    folder: Option<&str>,
    no_target_directory: bool,
    no_dereference: bool,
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
