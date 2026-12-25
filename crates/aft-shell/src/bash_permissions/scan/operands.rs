use std::path::{Path, PathBuf};
use tree_sitter::Node;

use crate::access_policy::{AccessOperation, GrantKind};

use super::super::{
    copied_links, copy_options, created_links, msys_path, option_paths, readability::Readable,
};
use super::unreadable_paths::KnownVars;
use super::{
    basename, command_parts, expanded_text, joined_path, known_start, literal_path_target,
    path_arg_target, path_args, program_name, resolve_physical, ExecutableNames, Part,
    PathArgTarget, ProcessPath,
};

/// A word a file command reads as a path.
#[derive(PartialEq, Eq)]
pub(super) enum PathWord<'a> {
    /// A word as written.
    Raw(&'a str),
    /// A path after quote removal, taken from an option word.
    Literal(String),
    /// Like `Literal`, for a path the command uses only as a folder.
    Folder(String),
    /// A path in an option word the scan can't separate.
    Unknown,
}

impl PathWord<'_> {
    pub(super) fn literal_absolute_target(&self) -> PathArgTarget {
        match self {
            Self::Raw(raw) => super::unreadable_paths::literal_word_target(raw),
            Self::Literal(_) | Self::Folder(_) => self.target(None),
            Self::Unknown => PathArgTarget::None,
        }
    }

    pub(super) fn target(&self, cwd: Option<&Path>) -> PathArgTarget {
        match self {
            Self::Raw(raw) => path_arg_target(raw, cwd),
            Self::Literal(text) => literal_path_target(text, cwd),
            Self::Folder(text) => match literal_path_target(text, cwd) {
                PathArgTarget::Paths(paths, process) => PathArgTarget::Paths(
                    paths,
                    process.into_iter().map(ProcessPath::whole).collect(),
                ),
                target => target,
            },
            Self::Unknown => PathArgTarget::RelativeToUnknown,
        }
    }

    /// Tell the report of the scan the certain start of a word whose rest is
    /// unknown.
    pub(super) fn report_start(
        &self,
        cwd: Option<&Path>,
        vars: KnownVars,
        operation: AccessOperation,
    ) {
        if let Self::Raw(raw) = self {
            known_start::report(raw, cwd, vars, operation);
        }
    }
}

pub(super) fn file_operands<'a>(
    head: &str,
    parts: &'a [Part],
    words: &[&'a str],
    cwd: Option<&Path>,
    settled: created_links::Settled<'_>,
) -> Vec<(PathWord<'a>, AccessOperation, GrantKind)> {
    use option_paths::OptionPath;
    use AccessOperation::{Read, Write};
    use GrantKind::{File, Subtree};

    let generic = || {
        path_args(parts).map(PathWord::Raw).chain(
            option_paths::option_paths(head, words)
                .into_iter()
                .map(|path| match path {
                    OptionPath::Raw(raw) => PathWord::Raw(raw),
                    OptionPath::Literal(text) => PathWord::Literal(text),
                    OptionPath::Unknown => PathWord::Unknown,
                }),
        )
    };
    if matches!(head, "cp" | "install" | "mv") {
        let literal: Vec<_> = words
            .iter()
            .map(|word| crate::bash_parse::decode_literal_word(word))
            .collect();
        if let Some(readings) = copy_options::readings(head, &literal) {
            let mut paths = Vec::new();
            let mut add = |word, operation, kind| {
                if let Some((_, prior, scope)) = paths.iter_mut().find(|(path, _, _)| path == &word)
                {
                    if operation == Write {
                        *prior = Write;
                    }
                    if kind == Subtree {
                        *scope = Subtree;
                    }
                } else {
                    paths.push((word, operation, kind));
                }
            };
            let mut unresolved = false;
            let mut unresolved_kind = File;
            for reading in &readings {
                let directories = head == "install" && reading.has(&["-d", "--directory"]);
                let links = head == "cp" && reading.has(&["-l", "--link", "-s", "--symbolic-link"]);
                let kind = if super::recursive_operands::copy_recurses(head, reading) {
                    Subtree
                } else {
                    File
                };
                let preserves = head == "cp"
                    && reading.has(&[
                        "-a",
                        "-d",
                        "-P",
                        "-r",
                        "-R",
                        "--archive",
                        "--no-dereference",
                        "--recursive",
                    ]);
                let (destination, sources) = if directories {
                    (None, reading.operands.as_slice())
                } else if let Some((destination, sources)) = reading.split() {
                    (Some(destination), sources)
                } else {
                    continue;
                };
                for source in sources {
                    if let Some(source) = source {
                        let writes = head == "mv"
                            || directories
                            || links
                            || (preserves && created_links::may_be_symlink(source, cwd));
                        add(
                            PathWord::Literal(source.clone()),
                            if writes { Write } else { Read },
                            kind,
                        );
                    } else {
                        unresolved = true;
                        if kind == Subtree {
                            unresolved_kind = Subtree;
                        }
                    }
                }
                if let Some(destination) = destination {
                    if let Some(destination) = destination {
                        let destination_kind = if kind == Subtree
                            && super::capturing_omitted_targets()
                            && super::recursive_operands::copy_landing::cp(
                                reading,
                                sources,
                                destination,
                                cwd,
                                settled,
                            )
                            .is_some_and(super::recursive_operands::copy_landing::Landing::record)
                        {
                            // Keep the named container check, but scope subtree
                            // checks to the paths that receive the copy.
                            File
                        } else {
                            kind
                        };
                        let word = if reading.folder.is_some() || sources.len() > 1 {
                            PathWord::Folder
                        } else {
                            PathWord::Literal
                        };
                        add(word(destination.clone()), Write, destination_kind);
                        // `cp` into a folder writes through a link that has
                        // the copied name there. (`mv` and `install` replace
                        // such a link.)
                        if head == "cp"
                            && super::capturing_omitted_targets()
                            && !reading.has(&["-T", "--no-target-directory"])
                        {
                            if is_folder(destination, cwd) {
                                for source in sources.iter().flatten() {
                                    if let Some(name) = copied_links::copied_name(
                                        source,
                                        reading.has(&["--parents"]),
                                    ) {
                                        let place = format!("{destination}/{name}");
                                        add(PathWord::Literal(place), Write, File);
                                    }
                                }
                            } else if created_links::holds_links(destination, cwd) {
                                // The line moves or copies a folder here
                                // first, with links the scan can't list.
                                add(PathWord::Unknown, Write, File);
                            }
                        }
                    } else {
                        unresolved = true;
                        if kind == Subtree {
                            unresolved_kind = Subtree;
                        }
                    }
                }
            }
            // The option reader reserves a place for an expanded operand.
            // Ask about any known paths in those words without promoting an
            // unrelated literal source to a write.
            if unresolved {
                for word in generic() {
                    let unresolved = match &word {
                        PathWord::Raw(raw) => crate::bash_parse::decode_literal_word(raw).is_none(),
                        PathWord::Literal(_) | PathWord::Folder(_) => false,
                        PathWord::Unknown => true,
                    };
                    if unresolved {
                        add(word, Write, unresolved_kind);
                    }
                }
            }
            return paths;
        }
    }
    let operation = if matches!(head, "cat" | "source" | ".") {
        Read
    } else {
        Write
    };
    let kind = super::recursive_operands::file_command_scope(head, words);
    generic().map(|word| (word, operation, kind)).collect()
}

fn is_folder(text: &str, cwd: Option<&Path>) -> bool {
    matches!(literal_path_target(text, cwd), PathArgTarget::Path(path) if path.is_dir())
}

pub(super) fn copy_path(word: &str, cwd: Option<&Path>) -> Result<Option<PathBuf>, ()> {
    match path_arg_target(word, cwd) {
        PathArgTarget::Path(path) => Ok(Some(path)),
        PathArgTarget::Paths(..) | PathArgTarget::RelativeToUnknown => Err(()),
        PathArgTarget::Dynamic | PathArgTarget::None => Ok(None),
    }
}

/// A copied link itself, not the file it leads to before the copy.
pub(super) fn symbolic_link_path(word: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let text =
        crate::bash_parse::decode_literal_word(word).or_else(|| expanded_text(word, cwd).ok())?;
    let text = match msys_path::to_native(&text) {
        msys_path::Native::Same => text,
        msys_path::Native::Mapped(native) => native,
        msys_path::Native::Unknown => return None,
    };
    let joined = joined_path(&text, cwd)?;
    let path = resolve_physical(joined.parent()?)?.join(joined.file_name()?);
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_symlink())
        .then_some(path)
}

/// A tar command extracting from the pipe determines where the stream's
/// links are written.
pub(super) fn copy_tar_reader(
    head: &str,
    node: Node<'_>,
    source: &str,
    readable: &Readable,
    names: ExecutableNames,
) -> Option<Vec<String>> {
    let tar = copied_links::tar::is_tar;
    if !tar(head) || node.parent()?.kind() != "pipeline" {
        return None;
    }
    let next = node.next_named_sibling()?;
    if next.kind() != "command" || !tar(&program_name(basename(readable.head(next)?), names)) {
        return None;
    }
    Some(
        command_parts(source, next)
            .into_iter()
            .skip(1)
            .map(|part| part.text)
            .collect(),
    )
}
