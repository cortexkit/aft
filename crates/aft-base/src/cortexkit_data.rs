//! Path-only rules shared by file tools and project-content admission.

use std::path::Path;

pub const HOME_DATA_DIR: &str = ".local/share/cortexkit";
pub const WORKTREES: &str = "alfonso/worktrees";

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
    if let Some(std::path::Component::Normal(module)) =
        identity.components().nth(root.components().count())
    {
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
        return Some(Floor::Closed(folder));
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
