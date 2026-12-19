//! Write subtrees to check for protected paths before offering to run outside
//! the sandbox. The ordinary scan still checks the named destination with its
//! usual outside-project permission scope.

use super::super::super::created_links::Settled;
use super::super::{joined_path, literal_path_target, resolve_physical};
use super::{copy_options::Reading, remote, PathArgTarget};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::io::ErrorKind;
use std::path::Path;

pub(in super::super) fn cp(
    reading: &Reading,
    sources: &[Option<String>],
    destination: &str,
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> bool {
    if reading.has(&[
        "-T",
        "--no-target-directory",
        "--parents",
        "-b",
        "--backup",
        "-S",
        "--suffix",
    ]) {
        return false;
    }
    record_nested_writes(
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
    reading: &Reading,
    sources: &[Option<String>],
    destination: &str,
    target: &PathArgTarget,
    cwd: Option<&Path>,
    settled: Settled<'_>,
) -> bool {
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
        return false;
    }
    record_nested_writes(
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
) -> bool {
    let Some(destination) = decode_literal_word(destination) else {
        return false;
    };
    let decoded: Vec<_> = sources
        .iter()
        .map(|word| decode_literal_word(word))
        .collect();
    // Local-to-local scp may use the platform's cp and inherit its slash rules.
    record_nested_writes(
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

/// Return true only if every write is under a known child of the destination.
/// Otherwise the caller keeps the whole destination subtree. In particular,
/// cp and local scp can copy a single directory to a new name ending in `/`.
fn record_nested_writes<'a>(
    sources: impl Iterator<Item = Option<&'a str>>,
    target: &PathArgTarget,
    spelled: Option<&Path>,
    settled: Settled<'_>,
    creates_container: bool,
    accepts_source_slash: bool,
) -> bool {
    let (PathArgTarget::Path(container), Some(spelled)) = (target, spelled) else {
        return false;
    };
    if !settled(&[container, spelled]) {
        return false;
    }
    match std::fs::metadata(container) {
        Ok(metadata) if metadata.is_dir() && std::fs::read_dir(container).is_ok() => {}
        Err(error) if creates_container && error.kind() == ErrorKind::NotFound => {}
        _ => return false,
    }

    let mut landings = Vec::new();
    for source in sources {
        let Some(source) = source else { return false };
        let trimmed = source.trim_end_matches(std::path::is_separator);
        if (!accepts_source_slash && trimmed != source)
            || trimmed.rsplit(std::path::is_separator).next() == Some(".")
        {
            return false;
        }
        let Some(name) = Path::new(trimmed).file_name() else {
            return false;
        };
        let landing = container.join(name);
        // Do not assume the tool follows or replaces a destination link.
        if !settled(&[&landing, &spelled.join(name)])
            || resolve_physical(&landing).as_ref() != Some(&landing)
        {
            return false;
        }
        landings.push(landing);
    }
    for landing in &landings {
        super::record_omitted_target(landing, AccessOperation::Write, GrantKind::Subtree);
    }
    !landings.is_empty()
}
