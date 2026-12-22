//! Folder asks for paths through a folder the kernel gives each process for
//! itself (see `path_resolution::process_folder`). The shell and the scanner
//! find different files there, so a line with such a path also asks for the
//! exact command.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use super::{push_external_grant, PermissionAsk};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

pub(in crate::bash_permissions) struct ProcessPath {
    pub(super) path: PathBuf,
    /// The ask covers the whole folder `path`, not only the place the
    /// command names.
    subtree: bool,
}

impl ProcessPath {
    /// The place `path` names when it leads through a process folder: the
    /// path as written when its text spells that folder and names below it,
    /// else (through a link, or with a `..` after the folder, which leads
    /// wherever the names before it do) the folder itself.
    pub(super) fn of(path: &Path) -> Option<Self> {
        let process_folder = super::super::created_links::process_folder;
        let folder = process_folder(path)?;
        // The shortest start of the path that already leads there.
        let start = path
            .ancestors()
            .take_while(|start| process_folder(start).is_some())
            .last()?;
        let below = path.strip_prefix(start).ok()?;
        let spelled = super::super::normalize_path(start) == folder
            && !below.components().any(|name| name == Component::ParentDir);
        Some(if spelled {
            Self {
                path: folder.components().chain(below.components()).collect(),
                subtree: is_folder(path, below),
            }
        } else {
            Self::folder(folder)
        })
    }

    /// The whole folder `path`.
    pub(super) fn folder(path: PathBuf) -> Self {
        Self {
            path,
            subtree: true,
        }
    }

    /// The folder that holds the process folder `path` leads through, such as
    /// `/proc`: a pattern that matches one can match others there.
    pub(super) fn around(path: &Path) -> Option<Self> {
        let folder = super::super::created_links::process_folder(path)?;
        folder
            .parent()
            .map(|parent| Self::folder(parent.to_owned()))
    }

    /// The same path, asked for with everything below it.
    pub(super) fn whole(self) -> Self {
        Self::folder(self.path)
    }

    /// `kind` is the scope the command needs at the path. The files the
    /// scanner finds there say nothing about it.
    pub(super) fn push(
        self,
        asks: &mut Vec<PermissionAsk>,
        seen: &mut HashSet<String>,
        operation: AccessOperation,
        kind: GrantKind,
    ) {
        let grant = AccessGrant {
            path: self.path,
            operation,
            kind: if self.subtree {
                GrantKind::Subtree
            } else {
                kind
            },
        };
        push_external_grant(asks, seen, &grant.clone(), grant);
    }
}

/// Whether `path` must be a folder: the process folder itself, one of the
/// folders the kernel always puts there, or a path that ends with a `/`.
/// `below` is the part after the process folder.
fn is_folder(path: &Path, below: &Path) -> bool {
    let kernel_folder = |name: &str| {
        matches!(
            name,
            "attr" | "cwd" | "fd" | "fdinfo" | "map_files" | "net" | "ns" | "root" | "task"
        )
    };
    path.to_string_lossy().ends_with('/')
        || below.as_os_str().is_empty()
        || below.to_str().is_some_and(kernel_folder)
}
