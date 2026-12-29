//! Path-only rules shared by file tools and project-content admission.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const HOME_DATA_DIR: &str = ".local/share/cortexkit";
pub const WORKTREES: &str = "alfonso/worktrees";

/// The CortexKit data folders of this user, as configured: the one below
/// `home`, and the one that `XDG_DATA_HOME` names.
pub fn data_roots(home: &Path) -> Vec<PathBuf> {
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    std::iter::once(home.join(HOME_DATA_DIR))
        .chain(
            xdg.filter(|path| path.is_absolute())
                .map(|path| path.join("cortexkit")),
        )
        .collect()
}

/// The folder in a CortexKit data folder that holds the whole text of tool
/// results which a runner had to cut for its model. The runners write these
/// files; AFT opens one only for the session it was saved for.
pub const SAVED_OUTPUTS: &str = "tool-outputs";

/// The [`SAVED_OUTPUTS`] folder of every place that can be this user's CortexKit
/// data folder. The runners use the folder that all CortexKit programs share,
/// which on Windows is not among [`data_roots`].
pub fn saved_output_roots(home: &Path) -> Vec<PathBuf> {
    use cortexkit_paths::dirs::{with_env, SystemEnv};

    let mut roots = data_roots(home);
    if let Ok(shared) = with_env(&SystemEnv).cortexkit_data_dir() {
        if !roots.contains(&shared) {
            roots.push(shared);
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    roots.extend(test_data_folders::current());
    roots
        .into_iter()
        .map(|root| root.join(SAVED_OUTPUTS))
        .collect()
}

/// More CortexKit data folders for tests that run inside one process, where
/// the environment that names the real one is shared.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_data_folders {
    use std::path::PathBuf;
    use std::sync::RwLock;

    static FOLDERS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

    /// Add a temporary folder, as a resolved path, for the rest of the process.
    pub fn add(folder: PathBuf) {
        FOLDERS.write().unwrap().push(folder);
    }

    pub(crate) fn current() -> Vec<PathBuf> {
        FOLDERS.read().unwrap().clone()
    }
}

/// The working folder that `path` is or lies in, when it is one of an agent
/// whose project has no folder of its own:
/// `prefrontal/agents/<agent id>/workspace` under `data_root`. Both paths must
/// be in the same spelling. Names are compared exactly: on a system that
/// ignores letter case, a resolved path already has the spelling on disk, and
/// any other one keeps the protection of the data folder.
fn agent_workspace(data_root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(data_root).ok()?;
    let mut names = relative.components().map(|component| match component {
        Component::Normal(name) => Some(name),
        _ => None,
    });
    let mut next = || names.next().flatten();
    let (module, agents, id, workspace) = (next()?, next()?, next()?, next()?);
    // A later `..` could leave the folder again.
    (module == "prefrontal"
        && agents == "agents"
        && workspace == "workspace"
        && names.all(|name| name.is_some()))
    .then(|| data_root.join(module).join(agents).join(id).join(workspace))
}

/// Whether `path` lies in the working folder of any agent.
pub(crate) fn in_agent_workspace(data_root: &Path, path: &Path) -> bool {
    agent_workspace(data_root, path).is_some()
}

/// The agent's working folder that a session's project is or lies in. It holds
/// only that agent's own files, so for this session, and for no other one, it
/// follows the rules of ordinary project code. The worktrees, in contrast, are
/// open to every session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentWorkspace {
    /// The resolved folder first. A walk can report the configured spelling of
    /// the data folder instead.
    spellings: Arc<[PathBuf]>,
}

impl AgentWorkspace {
    /// The workspace of a session whose project is `configured`. `resolve`
    /// follows the links in that path.
    pub fn of_project(
        configured: &Path,
        resolve: impl FnOnce() -> PathBuf,
        home: &Path,
    ) -> Option<Self> {
        // Most projects end here, before anything on disk is looked up.
        if !configured
            .components()
            .any(|component| component.as_os_str() == "workspace")
        {
            return None;
        }
        let configured = crate::path_identity::normalize_path(configured);
        let resolved = crate::path_identity::normalize_path(&resolve());
        data_roots(home).iter().find_map(|data| {
            let root = crate::policy_path::policy_path(data);
            let own = agent_workspace(&root, &resolved)?;
            let relative = own.strip_prefix(&root).ok()?;
            let data = crate::path_identity::normalize_path(data);
            // A link in one agent's folder can lead to another agent's. The
            // session then belongs to neither.
            let led_elsewhere = [&data, &root].into_iter().any(|base| {
                agent_workspace(base, &configured)
                    .is_some_and(|named| named.strip_prefix(base) != Ok(relative))
            });
            if led_elsewhere {
                return None;
            }
            let mut spellings = vec![own.clone(), data.join(relative)];
            spellings.dedup();
            Some(Self {
                spellings: spellings.into(),
            })
        })
    }

    /// Whether `path` names the folder or an entry in it. This compares names
    /// only: a caller whose path can lead through a link resolves it first.
    pub fn holds(&self, path: &Path) -> bool {
        #[cfg(windows)]
        let path = &crate::windows_path::normalize_windows_path(path);
        !path
            .components()
            .any(|component| component == Component::ParentDir)
            && self.spellings.iter().any(|folder| path.starts_with(folder))
    }

    /// The resolved folder.
    pub fn folder(&self) -> &Path {
        &self.spellings[0]
    }
}

/// The staging prefix is deliberately not resolved: a link at that name must
/// not exempt its target elsewhere in the data folder.
pub fn closed_within(root: &Path, path: &Path, contains: fn(&Path, &Path) -> bool) -> bool {
    contains(path, root) && !in_staging(root, path)
}

fn in_staging(root: &Path, path: &Path) -> bool {
    // A walker can report a Windows path with a `\\?\` prefix while the
    // policy stores it without one. Do not resolve links or fold case.
    #[cfg(windows)]
    let (root, path) = (
        crate::windows_path::normalize_windows_path(root),
        crate::windows_path::normalize_windows_path(path),
    );
    path.starts_with(root.join("staging"))
}

/// Explain why a file tool cannot open a path under a closed data folder.
pub fn closed_denial_message(root: &Path, identity: &Path, original: &Path) -> String {
    let path = original.display();
    if let Some(Component::Normal(module)) = identity.components().nth(root.components().count()) {
        let module = module.to_string_lossy();
        format!("path '{path}' is in the {module} module's data folder. AFT's file tools never open it, because it can hold live databases. Use the {module} module's own commands, or ask the agent that owns it.")
    } else {
        format!("path '{path}' is denied by the access policy floor")
    }
}

#[derive(Clone, Copy)]
pub enum Floor {
    Closed(&'static str),
    ReadOnly(&'static str),
    Database,
    Credential,
}

/// Classify an entry under one resolved data root. The worktrees store project
/// code, so their filenames are subject only to the surrounding project rules.
/// An [`AgentWorkspace`] is exempt for one session only, so the caller checks it.
pub fn floor(root: &Path, path: &Path, write: bool) -> Option<Floor> {
    use crate::policy_path::contains_resolved;

    if !contains_resolved(path, root) {
        return None;
    }
    let module = path.components().nth(root.components().count())?;
    let module = module.as_os_str().to_str().unwrap_or_default();
    let same = |name: &str| {
        if cfg!(any(windows, target_os = "macos")) {
            module.eq_ignore_ascii_case(name)
        } else {
            module == name
        }
    };
    if same("alfonso") && contains_resolved(path, &root.join(WORKTREES)) {
        return None;
    }
    if let Some(folder) = ["run", "signing"].into_iter().find(|folder| same(folder)) {
        // The service writes its own log and every module's error output into
        // `run/logs`, beside its private files. An agent that looks for a fault
        // may read these; the checks for names below still apply.
        if write || folder != "run" || !is_service_log(root, path) {
            return Some(Floor::Closed(folder));
        }
    }

    let name = path.file_name()?.to_string_lossy();
    let folded = name.to_ascii_lowercase();
    let database_name = if cfg!(any(windows, target_os = "macos")) {
        &folded
    } else {
        name.as_ref()
    };
    let stem = ["-wal", "-shm", "-journal"]
        .into_iter()
        .find_map(|suffix| database_name.strip_suffix(suffix))
        .unwrap_or(database_name);
    if [".db", ".sqlite", ".sqlite3", ".db3"]
        .iter()
        .any(|ext| stem.ends_with(ext))
        || [".db.", ".sqlite.", ".sqlite3."]
            .iter()
            .any(|infix| stem.contains(infix))
    {
        return Some(Floor::Database);
    }
    if credential_name_folded(&folded) {
        return Some(Floor::Credential);
    }

    if write {
        return ["nats", "nats-hub", "ckbus"]
            .into_iter()
            .find(|folder| same(folder))
            .map(Floor::ReadOnly);
    }
    None
}

/// `run/logs` itself, or a text log directly in it: `<name>.log` or a rotated
/// `<name>.log.<number>`.
fn is_service_log(root: &Path, path: &Path) -> bool {
    let mut inside = path.components().skip(root.components().count() + 1);
    let is = |part: Option<Component<'_>>, name: &str| {
        part.is_some_and(|part| {
            part.as_os_str().eq_ignore_ascii_case(name)
                && (cfg!(any(windows, target_os = "macos")) || part.as_os_str() == name)
        })
    };
    if !is(inside.next(), "logs") {
        return false;
    }
    match (inside.next(), inside.next()) {
        (None, _) => true,
        (Some(Component::Normal(name)), None) => {
            let name = name.to_string_lossy();
            let name = match name.rsplit_once('.') {
                Some((log, number))
                    if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    log
                }
                _ => name.as_ref(),
            };
            name.ends_with(".log")
        }
        _ => false,
    }
}

/// Whether a basename matches the names AFT protects in its own data directory.
pub fn is_credential_name(name: &str) -> bool {
    credential_name_folded(&name.to_ascii_lowercase())
}

fn credential_name_folded(name: &str) -> bool {
    ["token", "secret", "credential"]
        .iter()
        .any(|word| name.contains(word))
        || [".pem", ".p12", ".key", ".jwt", ".nk", ".creds"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

#[cfg(all(test, windows))]
#[test]
fn cortexkit_data_staging_admits_a_verbatim_windows_path() {
    use crate::policy_path::contains_resolved;

    let root = Path::new(r"C:\home\.local\share\cortexkit");
    let staging = Path::new(r"\\?\C:\home\.local\share\cortexkit\staging\note.txt");
    let closed = Path::new(r"\\?\C:\home\.local\share\cortexkit\module\note.txt");
    assert!(!closed_within(root, staging, contains_resolved));
    assert!(closed_within(root, closed, contains_resolved));
}

#[cfg(test)]
#[path = "cortexkit_data_tests.rs"]
mod tests;
