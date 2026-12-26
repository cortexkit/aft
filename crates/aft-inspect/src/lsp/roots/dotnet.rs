use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use aft_base::network_share::look;

use super::{find_workspace_root_matching, RootPathMode};
use crate::lsp::applicability_cache::{observe_listing, observe_path};
use crate::lsp::registry::ServerKind;

pub(crate) fn marker_suffix(kind: &ServerKind, marker: &str) -> Option<&'static str> {
    match (kind, marker) {
        (ServerKind::CSharp | ServerKind::Razor | ServerKind::FSharp, ".sln") => Some(".sln"),
        (ServerKind::CSharp | ServerKind::Razor | ServerKind::FSharp, ".slnx") => Some(".slnx"),
        (ServerKind::CSharp | ServerKind::Razor, ".csproj") => Some(".csproj"),
        (ServerKind::FSharp, ".fsproj") => Some(".fsproj"),
        _ => None,
    }
}

const SUFFIXES: [&str; 4] = [".sln", ".slnx", ".csproj", ".fsproj"];

pub(crate) fn name_has_suffix(name: &str, suffix: &str) -> bool {
    name.get(name.len().saturating_sub(suffix.len())..)
        .is_some_and(|ending| ending.eq_ignore_ascii_case(suffix))
}

type DirectoryMarkers = HashSet<&'static str>;

/// Share positive and negative listings across files and servers in one walk.
/// A new walk rechecks for solution and project files added or removed since then.
#[derive(Default)]
pub(crate) struct DirectoryListings(HashMap<PathBuf, DirectoryMarkers>);

fn markers_in(dir: &Path) -> DirectoryMarkers {
    observe_listing(dir);
    let Ok(entries) = look::read_dir(dir) else {
        return DirectoryMarkers::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let suffix = SUFFIXES
                .into_iter()
                .find(|suffix| name_has_suffix(&name, suffix))?;
            let path = entry.path();
            observe_path(&path);
            look::is_file(path).then_some(suffix)
        })
        .collect()
}

pub(crate) fn find_root(
    kind: &ServerKind,
    file: &Path,
    markers: &[String],
    boundary: Option<&Path>,
    mode: RootPathMode,
    listings: &mut DirectoryListings,
) -> Option<PathBuf> {
    let suffixes = markers
        .iter()
        .filter_map(|marker| marker_suffix(kind, marker));
    let names = markers
        .iter()
        .filter(|marker| marker_suffix(kind, marker).is_none());
    let has_suffixes = suffixes.clone().next().is_some();
    find_workspace_root_matching(file, boundary, mode, |dir| {
        names.clone().any(|name| {
            let path = dir.join(name);
            observe_path(&path);
            look::exists(path)
        }) || (has_suffixes && {
            let found = listings
                .0
                .entry(dir.to_path_buf())
                .or_insert_with(|| markers_in(dir));
            suffixes.clone().any(|suffix| found.contains(suffix))
        })
    })
}
