//! Folder asks for paths through a folder the kernel gives each process for
//! itself (see `path_resolution::process_place`). The shell and the scanner
//! find different files there, so a line with such a path also asks for the
//! exact command.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use super::{push_external_grant, PermissionAsk};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

#[derive(Clone)]
pub(in crate::bash_permissions) struct ProcessPath {
    pub(super) path: PathBuf,
    /// The ask covers the whole folder `path`, not only the place the
    /// command names.
    subtree: bool,
}

impl ProcessPath {
    /// The place `path` names when it leads through a process folder: that
    /// folder with the part of the path behind it. A `..` there leads
    /// wherever the names before it do, so it gives the folder itself.
    pub(in crate::bash_permissions) fn of(path: &Path) -> Option<Self> {
        let (mut place, rest) = super::super::created_links::process_place(path)?;
        if rest.components().any(|name| name == Component::ParentDir) {
            return Some(Self::folder(place));
        }
        let subtree = is_folder(path, &rest);
        place.extend(&rest);
        Some(Self {
            path: place,
            subtree,
        })
    }

    /// `/proc` when `folder` is that folder and a match of `component` in it
    /// can be a process folder: other processes run when the command does.
    /// `folder` is a physical path.
    pub(in crate::bash_permissions) fn in_proc(folder: &Path, component: &str) -> Option<Self> {
        (folder == Path::new("/proc") && super::super::glob_matches::matches_process(component))
            .then(|| Self::folder(folder.to_owned()))
    }

    /// The whole folder `path`.
    fn folder(path: PathBuf) -> Self {
        Self {
            path,
            subtree: true,
        }
    }

    /// The place of a grant that the scan of nested code gave, when it is
    /// one in a process folder.
    pub(super) fn granted(grant: &AccessGrant) -> Option<Self> {
        super::super::path_resolution::own_process_folder(&grant.path).then(|| Self {
            path: grant.path.clone(),
            subtree: grant.kind == GrantKind::Subtree,
        })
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
        let grant = self.grant(operation, kind);
        push_external_grant(asks, seen, &grant.clone(), grant);
    }

    /// [`Self::push`] for each of `paths`. Returns whether there is one, and
    /// then the line must also ask for the exact command.
    pub(super) fn push_all(
        paths: Vec<Self>,
        asks: &mut Vec<PermissionAsk>,
        seen: &mut HashSet<String>,
        operation: AccessOperation,
        kind: GrantKind,
    ) -> bool {
        let any = !paths.is_empty();
        for path in paths {
            path.push(asks, seen, operation, kind);
        }
        any
    }

    pub(super) fn grant(self, operation: AccessOperation, kind: GrantKind) -> AccessGrant {
        AccessGrant {
            path: self.path,
            operation,
            kind: if self.subtree {
                GrantKind::Subtree
            } else {
                kind
            },
        }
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
