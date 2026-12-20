use super::*;
use crate::lsp::manager::LspManager;
use crate::lsp::roots::project_folder_for_file;
use parking_lot::Mutex;
use std::collections::BTreeSet;

#[path = "typescript_inputs.rs"]
mod inputs;

pub(super) fn prepare(
    manager: &Mutex<LspManager>,
    selected: &[(PathBuf, Vec<ServerKey>)],
    membership: &TsconfigMembershipCache,
    project_root: &Path,
    approved_folders: &[PathBuf],
    deadline: Instant,
    sweep: &mut ScopedSweep,
) -> HashSet<ServerKey> {
    let mut projects = HashMap::<_, BTreeSet<_>>::new();
    {
        let lsp = manager.lock();
        for (file, keys) in selected {
            for key in keys.iter().filter(|key| {
                matches!(key.kind, ServerKind::TypeScript(_))
                    && !lsp.server_supports_pull_for_file(key, file)
            }) {
                let dir = membership
                    .checked_project_directory(file, &key.root)
                    .or_else(|| file.parent())
                    .unwrap_or(&key.root);
                projects.entry(key).or_default().insert(dir.to_path_buf());
            }
        }
    }
    let mut probe = inputs::Probe::new(deadline);
    // Take all snapshots before waiting on any server, so a reload does not
    // spend the filesystem budget for another TypeScript SDK in the checkout.
    let snapshots = projects
        .into_iter()
        .map(|(key, dirs)| {
            let boundary = project_folder_for_file(&key.root, Some(project_root), approved_folders);
            let stamp = probe.snapshot(&dirs, boundary.as_deref().unwrap_or(&key.root));
            (key, stamp)
        })
        .collect::<Vec<_>>();
    let mut failed = HashSet::new();
    for (key, snapshot) in snapshots {
        if let Err(error) =
            LspManager::refresh_typescript_projects(manager, key, snapshot, deadline)
        {
            crate::slog_debug!(
                "could not refresh TypeScript projects in {}: {error}",
                key.root.display()
            );
            failed.insert(key.clone());
        }
    }
    for (file, keys) in selected {
        for key in keys.iter().filter(|key| failed.contains(*key)) {
            sweep
                .requested_reports
                .insert((file.clone(), key.clone()), Err(no_publish_reason().into()));
        }
    }
    failed
}
