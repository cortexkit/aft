use std::collections::{BTreeMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use aft_base::pinned_executable::{initialized_pin_directories, TASK_IMAGE_DIR};

use super::{authority, Analysis, NotProvable, ProgramRefusal, ProjectInputs};
use crate::agent_child_env::ManagedPathEntry;
use crate::bash_background::BashShell;
use crate::sandbox_spawn::host_lane_bounds::{self, WriteBounds};

/// Analyze the command and its launch shell with the bound on every sandboxed
/// session's write authority. Call afresh at filing and at each list check.
pub fn analyze_for_project(
    command: &str,
    shell: BashShell,
    shell_path: &Path,
    working_folder: &Path,
    environment: &BTreeMap<OsString, OsString>,
    project: ProjectInputs<'_>,
) -> Result<Analysis, NotProvable> {
    if shell != BashShell::Bash {
        return Err(NotProvable::LaunchShell);
    }
    let legacy_shims = project
        .storage_root
        .join(aft_base::gh_shim_paths::SHIMS_DIR_NAME);
    let storage = project.storage_root;
    let managed = project.managed_path;
    let policy = host_lane_bounds::derive(project)
        .and_then(|bounds| {
            let managed = match managed {
                Some((entries, task_io, _)) if bounds.managed_paths_protected => {
                    entries.retained(storage, task_io, environment)?
                }
                Some(_) => return Err(io::Error::other("managed PATH writes are not confined")),
                None => Vec::new(),
            };
            ProgramPolicy::new(bounds, managed)
        })
        .and_then(|mut policy| {
            // Standalone hosts can install their managed shim without an
            // initialized startup pin; that layout is also one-shot only.
            policy.pin.insert(&legacy_shims, true)?;
            Ok(policy)
        })
        .map_err(|_| NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))?;
    super::analyze(
        command,
        shell,
        shell_path,
        working_folder,
        environment,
        |spelling, canonical| policy.check(spelling, canonical),
    )
    .and_then(|analysis| {
        // Checked after analysis so a command refused for another reason
        // keeps that reason.
        match environment.get(OsStr::new("PATH")) {
            Some(path) => policy.check_search_path(path).map(|()| analysis),
            None => Ok(analysis),
        }
    })
}

struct ProgramPolicy {
    broad: bool,
    write: PathSet,
    pin: PathSet,
    task: PathSet,
    managed: Vec<ManagedPathEntry>,
}

impl ProgramPolicy {
    fn new(bounds: WriteBounds, managed: Vec<ManagedPathEntry>) -> io::Result<Self> {
        let mut policy = Self {
            broad: bounds.broad,
            write: PathSet::default(),
            pin: PathSet::default(),
            task: PathSet::default(),
            managed,
        };
        for path in bounds.trees {
            policy.write.insert(&path, true)?;
        }
        for path in bounds.files {
            policy.write.insert(&path, false)?;
        }
        // A managed entry is not an excuse to ignore an independent grant.
        // Check before adding the coarse bounds for ordinary task artifacts.
        for entry in &policy.managed {
            for path in std::iter::once(&entry.path).chain(entry.launcher.iter()) {
                let resolved = path.canonicalize()?;
                if policy.write.covers(path, &path.symlink_metadata()?)?
                    || policy
                        .write
                        .covers(&resolved, &resolved.symlink_metadata()?)?
                    || policy.write.names_below(path)
                {
                    return Err(io::Error::other(
                        "managed PATH overlaps an agent write grant",
                    ));
                }
            }
        }
        for pin in initialized_pin_directories() {
            policy.pin.insert(pin, true)?;
        }
        for root in bounds.task_roots {
            policy.task.insert(&root, true)?;
            policy.write.insert(&root, true)?;
        }
        Ok(policy)
    }

    fn check(&self, spelling: &Path, canonical: &Path) -> Result<(), ProgramRefusal> {
        let check_chain = |path| -> Result<_, ProgramRefusal> {
            let mut chain = Chain::new(self, Walk::Program);
            let mut resolved = PathBuf::new();
            chain.walk(path, &mut resolved)?;
            let resolved = resolved
                .symlink_metadata()
                .map_err(|_| ProgramRefusal::AgentWritable)?;
            let expected = canonical
                .symlink_metadata()
                .map_err(|_| ProgramRefusal::AgentWritable)?;
            if !resolved.is_file() || identity(&resolved) != identity(&expected) {
                return Err(ProgramRefusal::AgentWritable);
            }
            // A writable inode can be reached through a second name inside a
            // bound even if every ancestor of this name is protected.
            if expected.nlink() > 1 && can_change(canonical, &expected) {
                return Err(ProgramRefusal::AgentWritable);
            }
            Ok(())
        };
        check_chain(spelling)?;
        if spelling != canonical {
            check_chain(canonical)?;
        }
        Ok(())
    }

    /// An allowed program can start other programs by name (a `#!/usr/bin/env`
    /// interpreter, git's helpers, a build's compilers), found through this
    /// PATH outside the sandbox. So every entry must be absolute, and its
    /// folder chain must pass the write-bound check; see `Walk::Folder` for
    /// how that walk differs from the one for programs.
    fn check_search_path(&self, path: &OsStr) -> Result<(), NotProvable> {
        for entry in std::env::split_paths(path) {
            if !entry.is_absolute() {
                return Err(NotProvable::RelativePathEntry);
            }
            if let Some(managed) = self
                .managed
                .iter()
                .find(|managed| managed.path.as_os_str() == entry.as_os_str())
            {
                if !managed.same_directory() {
                    return Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable));
                }
                self.check_folder_links(&entry, managed.launcher.as_deref())
                    .map_err(NotProvable::ProgramPolicy)?;
                continue;
            }
            let mut chain = Chain::new(self, Walk::Folder);
            let mut folder = PathBuf::new();
            chain
                .walk(&entry, &mut folder)
                .map_err(NotProvable::ProgramPolicy)?;
            if !chain.missing {
                self.check_folder_links(&folder, None)
                    .map_err(NotProvable::ProgramPolicy)?;
            }
        }
        Ok(())
    }

    /// A program found by name in a PATH folder runs outside the sandbox, so
    /// no symlink there may lead into the write bounds (`npm link` puts one in
    /// a global bin folder that points into a project). Only symlinks are
    /// followed, each target walked like a PATH folder. A folder with more
    /// entries than the scan allows is refused rather than partly checked.
    fn check_folder_links(
        &self,
        folder: &Path,
        task_launcher: Option<&Path>,
    ) -> Result<(), ProgramRefusal> {
        const ENTRY_LIMIT: usize = 10_000;
        let refused = |_| ProgramRefusal::AgentWritable;
        // Bash skips a PATH entry that is not a folder.
        if !fs::metadata(folder).map_err(refused)?.is_dir() {
            return Ok(());
        }
        for (index, entry) in fs::read_dir(folder).map_err(refused)?.enumerate() {
            if index >= ENTRY_LIMIT {
                return Err(ProgramRefusal::AgentWritable);
            }
            let entry = entry.map_err(refused)?;
            if !entry.file_type().map_err(refused)?.is_symlink() {
                continue;
            }
            let target = fs::read_link(entry.path()).map_err(refused)?;
            // This one link was installed and checked while retaining the task
            // image. Other links still go through the ordinary write bounds.
            if entry.file_name() == "gh" && task_launcher == Some(target.as_path()) {
                continue;
            }
            Chain::new(self, Walk::Folder).walk(&target, &mut folder.to_path_buf())?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    Program,
    /// A PATH folder. AFT's own shim folders belong on PATH, so only the
    /// write bounds apply; a program found there is still refused when the
    /// command names it. A missing component ends the walk unless a write
    /// bound lies at or below it: a bound can name a folder that does not
    /// exist yet, and the agent may create it. Otherwise every folder above it
    /// passed, so the agent cannot create it.
    Folder,
}

struct Chain<'a> {
    policy: &'a ProgramPolicy,
    link_hops: usize,
    kind: Walk,
    missing: bool,
}

impl<'a> Chain<'a> {
    fn new(policy: &'a ProgramPolicy, kind: Walk) -> Self {
        Self {
            policy,
            link_hops: 0,
            kind,
            missing: false,
        }
    }

    fn walk(&mut self, spelling: &Path, resolved: &mut PathBuf) -> Result<(), ProgramRefusal> {
        if resolved.as_os_str().is_empty() && !spelling.is_absolute() {
            return Err(ProgramRefusal::AgentWritable);
        }
        for component in spelling.components() {
            match component {
                Component::RootDir | Component::Normal(_) => resolved.push(component),
                Component::ParentDir => {
                    resolved.pop();
                    continue;
                }
                Component::CurDir => continue,
                Component::Prefix(_) => return Err(ProgramRefusal::AgentWritable),
            }
            let meta = match resolved.symlink_metadata() {
                Ok(meta) => meta,
                // A folder this user cannot search hides what lies below it
                // from the agent too, and the folder itself already passed:
                // treat it as missing. macOS ships one in the default PATH
                // (`/usr/sbin/weakpass_edit` links into the root-only
                // `/usr/sbin/authserver`).
                Err(error)
                    if self.kind == Walk::Folder
                        && matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) =>
                {
                    if self.policy.write.names_below(resolved) {
                        return Err(ProgramRefusal::AgentWritable);
                    }
                    self.missing = true;
                    return Ok(());
                }
                Err(_) => return Err(ProgramRefusal::AgentWritable),
            };
            let covers = |set: &PathSet| {
                set.covers(resolved, &meta)
                    .map_err(|_| ProgramRefusal::AgentWritable)
            };
            if self.kind == Walk::Program
                && ((resolved
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case(TASK_IMAGE_DIR))
                    && covers(&self.policy.task)?)
                    || covers(&self.policy.pin)?)
            {
                return Err(ProgramRefusal::PinOrTaskImage);
            }
            if (self.policy.broad || covers(&self.policy.write)?) && can_change(resolved, &meta) {
                return Err(ProgramRefusal::AgentWritable);
            }
            if meta.is_symlink() {
                self.link_hops += 1;
                if self.link_hops > 40 {
                    return Err(ProgramRefusal::AgentWritable);
                }
                let target = fs::read_link(&resolved).map_err(|_| ProgramRefusal::AgentWritable)?;
                resolved.pop();
                self.walk(&target, resolved)?;
                if self.missing {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

fn can_change(path: &Path, metadata: &Metadata) -> bool {
    CString::new(path.as_os_str().as_bytes())
        .map_or(true, |path| authority::may_change(&path, metadata))
}

type Identity = (u64, u64);

fn identity(metadata: &Metadata) -> Identity {
    (metadata.dev(), metadata.ino())
}

#[derive(Default)]
struct PathSet {
    trees: HashSet<PathBuf>,
    files: HashSet<PathBuf>,
    tree_ids: HashSet<Identity>,
    file_ids: HashSet<Identity>,
}

impl PathSet {
    fn insert(&mut self, path: &Path, tree: bool) -> io::Result<()> {
        if !path.is_absolute() || path.as_os_str().as_bytes().contains(&0) {
            return Err(io::Error::other("write bound is not an absolute OS path"));
        }
        let paths = if tree {
            &mut self.trees
        } else {
            &mut self.files
        };
        paths.insert(path.to_path_buf());
        let target = aft_base::policy_path::canonicalize_lenient(path)
            .ok_or_else(|| io::Error::other("write bound is unreadable"))?;
        match target.symlink_metadata() {
            Ok(meta) => {
                let ids = if tree {
                    &mut self.tree_ids
                } else {
                    &mut self.file_ids
                };
                ids.insert(identity(&meta));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        paths.insert(target);
        Ok(())
    }

    /// Whether a bound tree or file is `path` itself or lies below it.
    fn names_below(&self, path: &Path) -> bool {
        self.trees
            .iter()
            .chain(&self.files)
            .any(|bound| bound.starts_with(path))
    }

    fn covers(&self, path: &Path, metadata: &Metadata) -> io::Result<bool> {
        if self.files.contains(path) || self.file_ids.contains(&identity(metadata)) {
            return Ok(true);
        }
        // Compare native identities as well as spellings. In particular, a
        // case-insensitive mount can give the same directory two spellings
        // without realpath folding both the same way. On a case-sensitive
        // mount this does not conflate distinct folders.
        for (index, ancestor) in path.ancestors().enumerate() {
            if self.trees.contains(ancestor) {
                return Ok(true);
            }
            if !self.tree_ids.is_empty() {
                let id = if index == 0 {
                    identity(metadata)
                } else {
                    identity(&ancestor.symlink_metadata()?)
                };
                if self.tree_ids.contains(&id) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
