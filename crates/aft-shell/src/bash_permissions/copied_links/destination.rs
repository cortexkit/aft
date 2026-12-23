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

#[derive(PartialEq, Eq)]
pub(super) struct Copy {
    tool: Tool,
    pub sources: Vec<String>,
    dest: Option<String>,
    force_dir: bool,
    no_target_dir: bool,
    known_layout: bool,
    /// `cp --parents`: each source lands under its whole path.
    pub(super) keeps_parents: bool,
    /// Whether the copy writes through links that already lie where its
    /// files land, instead of replacing them.
    pub(super) writes_through_links: bool,
    /// Whether the copy takes in the folders that links in a source lead to.
    pub(super) follows_folders: bool,
}

impl Copy {
    pub(super) fn parses(
        head: &str,
        args: &[String],
        unquote: &impl Fn(&str) -> String,
    ) -> Result<Vec<Self>, super::Unknown> {
        let tool = match head {
            "cp" => Tool::Cp,
            "rsync" => Tool::Rsync,
            "ditto" => Tool::Ditto,
            _ => return Ok(Vec::new()),
        };
        let words: Vec<_> = args
            .iter()
            .map(|arg| crate::bash_parse::decode_literal_word(arg).or_else(|| Some(unquote(arg))))
            .collect();
        if tool == Tool::Ditto {
            let mut plain = true;
            let mut known_layout = true;
            let mut sources = Vec::new();
            for (raw, word) in args.iter().zip(words.iter().flatten()) {
                if plain && word == "--" {
                    plain = false;
                } else if plain && word.starts_with('-') && word != "-" {
                    known_layout &= matches!(word.as_str(), "-v" | "-V");
                } else {
                    sources.push(raw.clone());
                }
            }
            let dest = sources.pop();
            return Ok(vec![Self {
                tool,
                sources,
                dest,
                force_dir: false,
                no_target_dir: false,
                known_layout,
                keeps_parents: false,
                writes_through_links: false,
                follows_folders: false,
            }]);
        }
        // Use the same GNU/BSD option readings as the folder and link-region
        // checks. Keep the original spelling where the word has expansions.
        let as_word = |word: &Option<String>| {
            let word = word.as_ref()?;
            Some(
                words
                    .iter()
                    .position(|decoded| decoded.as_ref() == Some(word))
                    .map_or_else(
                        || super::super::indirect::quote(word),
                        |index| args[index].clone(),
                    ),
            )
        };
        let readings =
            super::super::copy_options::readings(head, &words).ok_or(super::Unknown::Tree)?;
        let mut copies = Vec::new();
        for reading in readings {
            let copies_links = match tool {
                Tool::Cp => reading.has(&["-a", "-R", "-r", "--archive", "--recursive"]),
                Tool::Rsync => reading.has(&["-a", "-l", "--archive", "--links"]),
                Tool::Ditto => unreachable!(),
            };
            if !copies_links {
                continue;
            }
            let Some((dest, sources)) = reading.split() else {
                continue;
            };
            let copy = Self {
                tool: if tool == Tool::Cp {
                    Tool::Cp
                } else {
                    Tool::Rsync
                },
                sources: sources.iter().filter_map(as_word).collect(),
                dest: as_word(dest),
                force_dir: reading.folder.is_some(),
                no_target_dir: reading.has(&["-T", "--no-target-directory"]),
                known_layout: !reading.has(&["--parents", "--relative", "--files-from"])
                    && !(tool == Tool::Rsync && reading.has(&["-R"])),
                keeps_parents: tool == Tool::Cp && reading.has(&["--parents"]),
                // rsync replaces a link unless it is told to keep one to a
                // folder.
                writes_through_links: tool == Tool::Cp || reading.has(&["-K", "--keep-dirlinks"]),
                follows_folders: reading.has(&[
                    "-H",
                    "-L",
                    "-k",
                    "--dereference",
                    "--copy-links",
                    "--copy-dirlinks",
                    "--copy-unsafe-links",
                ]),
            };
            if !copies.contains(&copy) {
                copies.push(copy);
            }
        }
        Ok(copies)
    }

    pub(super) fn destination(
        &self,
        cwd: Option<&Path>,
        unquote: &impl Fn(&str) -> String,
        paths: &Paths<'_>,
    ) -> Option<PathBuf> {
        let dest = self.dest.as_deref()?;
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

    /// The folder the line names as the destination, even when the option
    /// readings leave open which names appear in it.
    pub(super) fn written_destination(
        &self,
        cwd: Option<&Path>,
        paths: &Paths<'_>,
    ) -> Option<PathBuf> {
        (paths.resolve)(self.dest.as_deref()?, cwd).ok().flatten()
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
