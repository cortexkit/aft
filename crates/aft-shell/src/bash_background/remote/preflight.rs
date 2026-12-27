use super::{
    append_environment_disclosure, checkout::Workspace, exec, runon_cd_refusal, runon_new_files,
    worker_shell, BgTask, BgTaskRegistry, DeferredDbWrites, Platform, RemoteRequestError,
    RunRequest,
};
use crate::bash_background::{persistence::NewServerFile, WorkdirFolderRefresh};
use aft_base::dir_identity::DirIdentity;
use std::{collections::BTreeMap, path::PathBuf};

type RequestResult = Result<RunRequest, RemoteRequestError>;

pub(super) enum Request {
    Ready(RequestResult),
    Refresh(Box<PendingRequest>),
}

pub(super) struct RequestBuilder {
    pub(super) task: std::sync::Arc<BgTask>,
    pub(super) root: PathBuf,
    pub(super) workdir: PathBuf,
    pub(super) command: String,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) timeout_seconds: u64,
    pub(super) preset: exec::PresetParams,
    pub(super) explicit_runon: bool,
    pub(super) worker_shims: Option<worker_shell::Shims>,
}

impl RequestBuilder {
    pub(super) fn prepare(
        self,
        published: &[(PathBuf, DirIdentity)],
        refresh: Option<WorkdirFolderRefresh>,
        timings: &mut exec::LaunchTimings,
        new_files: &mut Vec<NewServerFile>,
    ) -> Request {
        let workspace = match Workspace::resolve(&self.root, &self.workdir) {
            Ok(workspace) => workspace,
            Err(error) => return Request::Ready(Err(RemoteRequestError::Build(error))),
        };
        start_staged_probe(&self.task, workspace.worktree());
        let published = if self.explicit_runon { published } else { &[] };
        if workspace.admits(published) {
            return Request::Ready(self.finish(workspace, timings, new_files));
        }
        if let Some(refresh) = refresh.filter(|_| self.explicit_runon) {
            // Only the miss waits for the registry. Hand it to the remote worker
            // so the bash handler can release the root's executor write gate.
            Request::Refresh(Box::new(PendingRequest {
                builder: self,
                refresh,
            }))
        } else {
            Request::Ready(Err(RemoteRequestError::Build(
                workspace.refusal(&self.workdir),
            )))
        }
    }

    /// Build the request, and name the new files its command writes on the
    /// build server in `new_files`.
    fn finish(
        self,
        workspace: Workspace,
        timings: &mut exec::LaunchTimings,
        new_files: &mut Vec<NewServerFile>,
    ) -> RequestResult {
        let request = workspace.build_request(
            &self.workdir,
            &self.command,
            self.environment,
            self.timeout_seconds,
            &self.preset,
        );
        timings.enter("cd_snapshot_git");
        let request = request.map_err(RemoteRequestError::Build)?;
        if self.explicit_runon {
            if let Some(message) =
                runon_cd_refusal(&self.command, &request).map_err(RemoteRequestError::Build)?
            {
                return Err(RemoteRequestError::CdOutsideCheckout(message));
            }
            *new_files = runon_new_files(&self.command, &request)
                .map_err(RemoteRequestError::EditsCheckout)?;
        }
        Ok(worker_shell::remote_request(
            request,
            self.worker_shims.as_ref(),
        ))
    }
}

pub(super) struct PendingRequest {
    builder: RequestBuilder,
    refresh: WorkdirFolderRefresh,
}

impl PendingRequest {
    pub(super) async fn resolve(
        self,
        mut timings: exec::LaunchTimings,
    ) -> Result<(RequestResult, exec::LaunchTimings, Vec<NewServerFile>), String> {
        tokio::task::spawn_blocking(move || {
            timings.enter("project_folders_refresh");
            let fresh = (self.refresh.0)();
            timings.enter("workdir_repository_git");
            // Either checkout could have changed while the registry answered.
            let workspace = Workspace::resolve(&self.builder.root, &self.builder.workdir)
                .and_then(|workspace| workspace.require_approval(&self.builder.workdir, &fresh));
            if let Ok(workspace) = &workspace {
                start_staged_probe(&self.builder.task, workspace.worktree());
            }
            let mut new_files = Vec::new();
            let request = workspace
                .map_err(RemoteRequestError::Build)
                .and_then(|workspace| self.builder.finish(workspace, &mut timings, &mut new_files));
            (request, timings, new_files)
        })
        .await
        .map_err(|error| error.to_string())
    }
}

pub(super) fn persist(
    registry: &BgTaskRegistry,
    task: &BgTask,
    stripped: Option<Vec<String>>,
    request: Option<&mut RequestResult>,
    new_files: Vec<NewServerFile>,
) -> Result<(), String> {
    let mut db = DeferredDbWrites::new(registry, task);
    let mut state = task.state.lock().map_err(|_| "task lock poisoned")?;
    if let Some(stripped) = stripped {
        state.metadata.stripped_env_names = stripped;
        append_environment_disclosure(&mut state.metadata);
    }
    // Preflight checks all requested sibling paths, but Windows runners cannot mount them.
    if let Some(Ok(request)) = request {
        task.set_remote_completion_environment(&mut state.metadata, &request.env);
        if let Some(remote) = state.metadata.remote.as_mut() {
            remote.capture_notes.new_files = new_files;
        }
        if request.platform == Some(Platform::Windows) {
            state.metadata.omitted_windows_siblings = std::mem::take(&mut request.siblings);
        }
    }
    registry
        .persist_task_locked(task, &state.metadata, &mut db)
        .map_err(|e| e.to_string())
}

fn start_staged_probe(task: &BgTask, checkout: &std::path::Path) {
    let checkout = checkout.to_owned();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut probe = task
        .staged_probe
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *probe = None;
    if std::thread::Builder::new()
        .name("runon-staged-probe".into())
        .spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let staged = super::snapshot_paths::staged_changes(
                &checkout,
                std::path::Path::new("git"),
                deadline,
            );
            let _ = sender.send(staged);
        })
        .is_ok()
    {
        *probe = Some(receiver);
    }
}
