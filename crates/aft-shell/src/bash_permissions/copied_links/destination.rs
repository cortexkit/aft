use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::{record_target, Paths};

/// Where a copied source root can land, before adding a link's path below it.
pub(super) enum Placement {
    Filesystem(Vec<PathBuf>),
    Archive,
    Unknown,
}

impl Placement {
    /// Record every known target. Return whether all placements are known.
    pub(super) fn record(
        &self,
        relative: &Path,
        target: &Path,
        targets: &mut Vec<PathBuf>,
    ) -> bool {
        match self {
            Self::Filesystem(roots) => {
                let mut complete = true;
                for root in roots {
                    // A standalone source link has an empty relative path.
                    let link = if relative.as_os_str().is_empty() {
                        root.clone()
                    } else {
                        root.join(relative)
                    };
                    complete &= link
                        .parent()
                        .is_some_and(|parent| record_target(&parent.join(target), targets));
                }
                complete
            }
            // Without a known extraction folder only links staying within the
            // archived source tree have a predictable layout.
            Self::Archive => relative.parent().is_some_and(|parent| {
                let mut depth = parent.components().count();
                for component in target.components() {
                    match component {
                        Component::Normal(_) => depth += 1,
                        Component::CurDir => {}
                        Component::ParentDir if depth > 0 => depth -= 1,
                        _ => return false,
                    }
                }
                true
            }),
            Self::Unknown => false,
        }
    }
}

#[derive(PartialEq, Eq)]
enum Tool {
    Cp,
    Rsync,
    Ditto,
}

pub(super) struct Copy<'a> {
    tool: Tool,
    pub sources: Vec<&'a str>,
    dest: Option<&'a str>,
    force_dir: bool,
    no_target_dir: bool,
    known_layout: bool,
}

impl<'a> Copy<'a> {
    pub(super) fn parse(
        head: &str,
        args: &'a [String],
        unquote: &impl Fn(&str) -> String,
    ) -> Option<Self> {
        let tool = match head {
            "cp" => Tool::Cp,
            "rsync" => Tool::Rsync,
            "ditto" => Tool::Ditto,
            _ => return None,
        };
        let mut copies = tool == Tool::Ditto;
        let mut copy = Self {
            tool,
            sources: Vec::new(),
            dest: None,
            force_dir: false,
            no_target_dir: false,
            known_layout: true,
        };
        let mut operands_only = false;
        let mut args = args.iter().map(String::as_str);
        while let Some(raw) = args.next() {
            let word = unquote(raw);
            if operands_only || word == "-" || !word.starts_with('-') {
                copy.sources.push(raw);
                continue;
            }
            // GNU can permute cp's operands, but BSD may interpret an option
            // after a source as another operand, changing the destination.
            if copy.tool == Tool::Cp && !copy.sources.is_empty() {
                copy.known_layout = false;
            }
            if word == "--" {
                operands_only = true;
            } else if let Some(long) = word.strip_prefix("--") {
                let (name, value) = long
                    .split_once('=')
                    .map_or((long, None), |(n, v)| (n, Some(v)));
                match (&copy.tool, name) {
                    (Tool::Cp | Tool::Rsync, "archive")
                    | (Tool::Cp, "recursive")
                    | (Tool::Rsync, "links") => copies = true,
                    (Tool::Cp, "target-directory") => {
                        copy.force_dir = true;
                        copy.dest = if value.is_some() {
                            raw.strip_prefix("--target-directory=")
                        } else {
                            args.next()
                        };
                    }
                    (Tool::Cp, "no-target-directory") => copy.no_target_dir = true,
                    (Tool::Cp, "no-preserve" | "sparse" | "suffix")
                    | (
                        Tool::Rsync,
                        "exclude" | "include" | "filter" | "exclude-from" | "include-from"
                        | "chmod" | "chown" | "bwlimit",
                    ) => {
                        if value.is_none() {
                            args.next();
                        }
                    }
                    (
                        Tool::Cp,
                        "backup" | "copy-contents" | "dereference" | "force" | "interactive"
                        | "link" | "no-clobber" | "no-dereference" | "one-file-system" | "preserve"
                        | "reflink" | "remove-destination" | "symbolic" | "update" | "verbose",
                    )
                    | (
                        Tool::Rsync,
                        "recursive" | "verbose" | "progress" | "delete" | "dry-run"
                        | "ignore-existing" | "update",
                    ) => {}
                    // For example, cp --parents and rsync --relative change
                    // the copied tree's path, and ditto -x extracts an archive.
                    _ => copy.known_layout = false,
                }
            } else {
                for (offset, option) in word.char_indices().skip(1) {
                    let end = offset + option.len_utf8();
                    match (&copy.tool, option) {
                        (Tool::Cp, 'a' | 'R' | 'r') | (Tool::Rsync, 'a' | 'l') => copies = true,
                        (Tool::Cp, 'T') => copy.no_target_dir = true,
                        (Tool::Cp, 't') => {
                            copy.force_dir = true;
                            copy.dest = if end == word.len() {
                                args.next()
                            } else {
                                raw.strip_prefix(&word[..end])
                            };
                            break;
                        }
                        (Tool::Cp, 'S') | (Tool::Rsync, 'e' | 'f' | 'B') => {
                            if end == word.len() {
                                args.next();
                            }
                            break;
                        }
                        (
                            Tool::Cp,
                            'b' | 'd' | 'f' | 'H' | 'i' | 'l' | 'L' | 'n' | 'P' | 'p' | 's' | 'u'
                            | 'v' | 'x',
                        )
                        | (
                            Tool::Rsync,
                            'c' | 'D' | 'g' | 'H' | 'i' | 'k' | 'K' | 'n' | 'o' | 'p' | 'P' | 'q'
                            | 'r' | 'S' | 't' | 'u' | 'v' | 'x' | 'z',
                        )
                        | (Tool::Ditto, 'v' | 'V') => {}
                        _ => copy.known_layout = false,
                    }
                }
            }
        }
        if !copy.force_dir {
            copy.dest = copy.sources.pop();
        }
        copies.then_some(copy)
    }

    pub(super) fn destination(
        &self,
        cwd: Option<&Path>,
        unquote: &impl Fn(&str) -> String,
        paths: &Paths<'_>,
    ) -> Option<PathBuf> {
        let dest = self.dest?;
        let word = unquote(dest);
        // The resolver can reduce a glob to its prefix. That prefix is not
        // the name of the destination the shell will pass to the program.
        if !self.known_layout
            || word.contains(['*', '?', '['])
            || (self.tool == Tool::Rsync && word.contains(':'))
        {
            return None;
        }
        (paths.resolve)(dest, cwd).ok().flatten()
    }

    pub(super) fn place(
        &self,
        source: &str,
        resolved: &Path,
        dest: Option<&Path>,
        unquote: &impl Fn(&str) -> String,
    ) -> Placement {
        let Some(dest) = dest else {
            return Placement::Unknown;
        };
        let word = unquote(source);
        let source = word.trim_end_matches(std::path::is_separator);
        let trailing_slash = source.len() != word.len();
        let contents = self.tool == Tool::Ditto && resolved.is_dir()
            || self.tool == Tool::Rsync && trailing_slash
            || source.rsplit(std::path::is_separator).next() == Some(".");
        if contents || self.no_target_dir {
            return Placement::Filesystem(vec![dest.to_owned()]);
        }

        let nested = if self.force_dir || self.sources.len() > 1 {
            true
        } else {
            match std::fs::metadata(dest) {
                Ok(metadata) => metadata.is_dir(),
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(_) => return Placement::Unknown,
            }
        };
        if !nested {
            return Placement::Filesystem(vec![dest.to_owned()]);
        }
        // Use the operand's name, not the name of an object a source link
        // points to. A bare tilde instead takes the name of the home folder.
        let name = if source.starts_with('~') && !source.contains(std::path::is_separator) {
            resolved.file_name()
        } else {
            Path::new(source).file_name()
        };
        let Some(name) = name else {
            return Placement::Unknown;
        };
        let mut roots = vec![dest.join(name)];
        if self.tool == Tool::Cp && trailing_slash && !self.force_dir {
            // BSD cp copies the contents of a source ending in a slash;
            // GNU cp still appends the source's basename.
            roots.push(dest.to_owned());
        }
        Placement::Filesystem(roots)
    }
}
