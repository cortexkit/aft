use super::*;
use crate::lsp::manager::{watched_freshness::TypescriptRefreshEpoch, LspManager};
use crate::lsp::roots::project_folder_for_file;
use parking_lot::Mutex;
use std::collections::BTreeMap;

#[path = "typescript_inputs.rs"]
mod inputs;

#[derive(Default)]
struct Project {
    files: Vec<PathBuf>,
    before: Option<inputs::Snapshot>,
}

struct ServerProjects {
    boundary: PathBuf,
    projects: BTreeMap<PathBuf, Project>,
}

#[derive(Default)]
pub(super) struct Refreshes {
    ready: Vec<(ServerKey, TypescriptRefreshEpoch, ServerProjects)>,
    failed: HashSet<ServerKey>,
    recheck: Option<(inputs::Probe, Duration)>,
}

pub(super) fn prepare(
    manager: &Mutex<LspManager>,
    selected: &[(PathBuf, Vec<ServerKey>)],
    membership: &TsconfigMembershipCache,
    project_root: &Path,
    approved_folders: &[PathBuf],
    deadline: Instant,
    sweep: &mut ScopedSweep,
) -> Refreshes {
    let mut projects = HashMap::<_, BTreeMap<_, Project>>::new();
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
                projects
                    .entry(key)
                    .or_default()
                    .entry(dir.to_path_buf())
                    .or_default()
                    .files
                    .push(file.clone());
            }
        }
    }
    let mut probe = inputs::Probe::new(deadline);
    // Take all snapshots before waiting on any server, so a reload does not
    // spend the filesystem budget for another TypeScript SDK in the checkout.
    let snapshots = projects
        .into_iter()
        .map(|(key, mut projects)| {
            let boundary = project_folder_for_file(&key.root, Some(project_root), approved_folders);
            let boundary = boundary.as_deref().unwrap_or(&key.root).to_path_buf();
            for (dir, project) in &mut projects {
                project.before = probe.snapshot(dir, &boundary);
            }
            (key.clone(), ServerProjects { boundary, projects })
        })
        .collect::<Vec<_>>();
    let remaining_time = probe.remaining_time();
    let mut refreshes = Refreshes {
        recheck: Some((probe, remaining_time)),
        ..Refreshes::default()
    };
    let work_deadline = before_recheck(deadline, remaining_time);
    for (key, server) in snapshots {
        let inputs = server.projects.iter().map(|(dir, project)| {
            (
                dir.as_path(),
                project.before.and_then(inputs::Snapshot::reload_baseline),
            )
        });
        match LspManager::refresh_typescript_projects(manager, &key, inputs, work_deadline) {
            Ok(epoch) => refreshes.ready.push((key, epoch, server)),
            Err(error) => {
                crate::slog_debug!(
                    "could not refresh TypeScript projects in {}: {error}",
                    key.root.display()
                );
                for project in server.projects.into_values() {
                    reject_reports(sweep, &key, project.files);
                }
                refreshes.failed.insert(key);
            }
        }
    }
    refreshes
}

impl Refreshes {
    pub(super) fn failed(&self, key: &ServerKey) -> bool {
        self.failed.contains(key)
    }

    pub(super) fn work_deadline(&self, deadline: Instant) -> Instant {
        match &self.recheck {
            Some((_, remaining_time)) if !self.ready.is_empty() => {
                before_recheck(deadline, *remaining_time)
            }
            _ => deadline,
        }
    }

    pub(super) fn finish(
        self,
        manager: &Mutex<LspManager>,
        sweep: &mut ScopedSweep,
        deadline: Instant,
    ) {
        let Some((mut probe, remaining_time)) = self.recheck else {
            return;
        };
        probe.start_recheck(deadline, remaining_time);
        for (key, epoch, server) in self.ready {
            let projects = server
                .projects
                .into_iter()
                .map(|(dir, project)| {
                    let verified = project
                        .before
                        .filter(|before| probe.snapshot(&dir, &server.boundary) == Some(*before));
                    (dir, verified, project.files)
                })
                .collect::<Vec<_>>();
            let current = manager.lock().finish_typescript_project_refresh(
                &key,
                epoch,
                projects.iter().map(|(dir, verified, _)| {
                    (
                        dir.as_path(),
                        verified.and_then(inputs::Snapshot::reload_baseline),
                    )
                }),
            );
            for (_, verified, files) in projects {
                // A reload can confirm this report even if the snapshot can't
                // track changes behind a link or in paths named by a config.
                if !current || verified.is_none() {
                    reject_reports(sweep, &key, files);
                }
            }
        }
    }
}

fn before_recheck(deadline: Instant, remaining_time: Duration) -> Instant {
    deadline.checked_sub(remaining_time).unwrap_or(deadline)
}

fn reject_reports(sweep: &mut ScopedSweep, key: &ServerKey, files: Vec<PathBuf>) {
    for file in files {
        // A failed analysis is already incomplete. Keep its specific reason so
        // a caller can distinguish a sync timeout from unverified project inputs.
        sweep
            .requested_reports
            .entry((file, key.clone()))
            .and_modify(|report| {
                if report.is_ok() {
                    *report = Err(no_publish_reason().into());
                }
            })
            .or_insert_with(|| Err(no_publish_reason().into()));
    }
}
