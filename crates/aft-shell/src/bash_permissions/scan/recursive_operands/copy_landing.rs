//! Write subtrees to check for protected paths before offering to run outside
//! the sandbox. The ordinary scan still checks the named destination with its
//! usual outside-project permission scope.

use super::super::super::created_links::Settled;
use super::super::{joined_path, literal_path_target, resolve_physical};
use super::{copy_options, copy_recurses, folder_options, remote, PathArgTarget};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(in super::super) struct Landing {
    container: PathBuf,
    writes: Vec<PathBuf>,
}

impl Landing {
    pub(in super::super) fn record(self) -> bool {
        for path in self.writes {
            super::record_omitted_target(&path, AccessOperation::Write, GrantKind::Subtree);
        }
        true
    }

    fn targets(self) -> impl Iterator<Item = AccessGrant> {
        std::iter::once((self.container, GrantKind::File))
            .chain(
                self.writes
                    .into_iter()
                    .map(|path| (path, GrantKind::Subtree)),
            )
            .map(|(path, kind)| AccessGrant {
                path,
                operation: AccessOperation::Write,
                kind,
            })
    }
}

pub(in super::super) fn cp(
    reading: &copy_options::Reading,
    sources: &[Option<String>],
    destination: &str,
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> Option<Landing> {
    if reading.has(&[
        "-T",
        "--no-target-directory",
        "--parents",
        "-b",
        "--backup",
        "-S",
        "--suffix",
    ]) {
        return None;
    }
    prove_nested_writes(
        sources.iter().map(Option::as_deref),
        &literal_path_target(destination, cwd),
        joined_path(destination, cwd).as_deref(),
        settled,
        false,
        // BSD cp copies the contents of a source ending in a slash, whereas
        // GNU cp uses the basename. Only GNU cp accepts -t.
        reading.folder.is_some(),
    )
}

pub(super) fn rsync(
    reading: &copy_options::Reading,
    sources: &[Option<String>],
    destination: &str,
    target: &PathArgTarget,
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> Option<Landing> {
    if reading.has(&[
        "-R",
        "--relative",
        "--files-from",
        "--read-batch",
        "-b",
        "--backup",
        "--suffix",
        "--delete-missing-args",
    ]) || !reading.auxiliary_outputs.is_empty()
        || !reading.link_destinations.is_empty()
    {
        return None;
    }
    prove_nested_writes(
        sources.iter().map(Option::as_deref).map(local),
        target,
        joined_path(destination, cwd).as_deref(),
        settled,
        destination.ends_with('/') || sources.len() > 1,
        // A trailing slash on the source copies its contents into the
        // destination, not into a subdirectory named after the source.
        false,
    )
}

pub(super) fn scp(
    sources: &[&str],
    destination: &str,
    target: &PathArgTarget,
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> Option<Landing> {
    let destination = decode_literal_word(destination)?;
    let decoded: Vec<_> = sources
        .iter()
        .map(|word| decode_literal_word(word))
        .collect();
    // Local-to-local scp may use the platform's cp and inherit its slash rules.
    prove_nested_writes(
        decoded.iter().map(Option::as_deref).map(local),
        target,
        joined_path(&destination, cwd).as_deref(),
        settled,
        false,
        false,
    )
}

fn local(word: Option<&str>) -> Option<&str> {
    word.filter(|word| !remote(word))
}

/// A literal argument known to be a write container, not a recursive read.
/// All supported readings must agree about which word is the destination and
/// prove where the copied files will land. An equal spelling elsewhere in argv
/// still needs its own check.
pub(in super::super) fn escape_destination(
    head: &str,
    words: &[&str],
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> Option<(usize, String, Vec<AccessGrant>)> {
    if !matches!(head, "cp" | "rsync" | "scp") {
        return None;
    }
    let decoded: Vec<_> = words.iter().map(|word| decode_literal_word(word)).collect();
    if decoded.iter().any(Option::is_none) {
        return None;
    }
    if head == "scp" {
        let (sources, Some(raw)) = folder_options::recursive_copy_operands(head, words)? else {
            return None;
        };
        let index = words.iter().position(|&word| std::ptr::eq(word, raw))?;
        let value = decoded.get(index)?.as_ref()?;
        if remote(value) {
            return None;
        }
        let target = super::path_arg_target(raw, cwd);
        let landing = scp(&sources, raw, &target, cwd, settled)?;
        return Some((index, value.clone(), landing.targets().collect()));
    }
    let mut slot: Option<(usize, String)> = None;
    let mut targets = Vec::new();
    for reading in copy_options::readings(head, &decoded)? {
        if !copy_recurses(head, &reading) || reading.has(&["--remote-option", "-M"]) {
            return None;
        }
        let (value, sources) = reading.split()?;
        let value = value.as_deref()?;
        let index = reading.destination_word()?;
        if slot
            .as_ref()
            .is_some_and(|(prior, text)| *prior != index || text != value)
        {
            return None;
        }
        let landing = if head == "cp" {
            cp(&reading, sources, value, cwd, settled)
        } else if remote(value) {
            return None;
        } else {
            let target = literal_path_target(value, cwd);
            rsync(&reading, sources, value, &target, cwd, settled)
        }?;
        targets.extend(landing.targets());
        slot = Some((index, value.to_owned()));
    }
    slot.map(|(index, value)| (index, value, targets))
}

/// Prove that every write is under a known child of the destination.
/// Otherwise the caller keeps the whole destination subtree. In particular,
/// cp and local scp can copy a single directory to a new name ending in `/`.
fn prove_nested_writes<'a>(
    sources: impl Iterator<Item = Option<&'a str>>,
    target: &PathArgTarget,
    spelled: Option<&Path>,
    settled: Settled<'_>,
    creates_container: bool,
    accepts_source_slash: bool,
) -> Option<Landing> {
    let (PathArgTarget::Path(container), Some(spelled)) = (target, spelled) else {
        return None;
    };
    if !settled(&[container, spelled]) {
        return None;
    }
    match std::fs::metadata(container) {
        Ok(metadata) if metadata.is_dir() && std::fs::read_dir(container).is_ok() => {}
        Err(error) if creates_container && error.kind() == ErrorKind::NotFound => {}
        _ => return None,
    }

    let mut landings = Vec::new();
    for source in sources {
        let source = source?;
        let trimmed = source.trim_end_matches(std::path::is_separator);
        if (!accepts_source_slash && trimmed != source)
            || trimmed.rsplit(std::path::is_separator).next() == Some(".")
        {
            return None;
        }
        let name = Path::new(trimmed).file_name()?;
        let landing = container.join(name);
        // Do not assume the tool follows or replaces a destination link.
        if !settled(&[&landing, &spelled.join(name)])
            || resolve_physical(&landing).as_ref() != Some(&landing)
        {
            return None;
        }
        landings.push(landing);
    }
    (!landings.is_empty()).then(|| Landing {
        container: container.clone(),
        writes: landings,
    })
}
