//! `shell.scan`: a module of the person asks what a shell command would touch.
//!
//! The answer is information for the module's own rules. AFT's checks before
//! `bash` run afterwards as always. A scan opens no project and starts
//! nothing, so it needs no lane: it runs on a blocking thread, at most
//! [`TURNS`] at a time for each caller.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use subc_protocol::scope::ScopeStamp;
use subc_protocol::{ErrorBody, Frame, Principal};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::management_dispatch::{send_management_response, send_provider_error};
use super::{
    harness_forces_untrusted, principal_label, resolve_route_project_root, settings,
    DispatchPathMetrics, Executor, ManagementAdmission, ManagementIdentity, ProjectRootId,
    Response, ResponseTaskGuard, WriterSender,
};
use crate::access_policy::{AccessPolicy, GrantKind};
use crate::config::Config;
use crate::config_resolve::{resolve_config_for_mode, ConfigMode, ConfigTier};
use crate::subc_config::ApprovedUser;
use aft_tools::commands::shell_scan::{Refusal, Request, Shell, BUSY, PROJECT_REQUIRED};
pub(super) use aft_tools::commands::shell_scan::{FORMAT as CAPABILITY, OPERATION, TIME_LIMIT};
pub(super) const PROJECT_CAPABILITY: &str = "shell-scan-project/v1";

/// Scans of one caller that run at the same time.
const TURNS: usize = 2;
/// What a scan may take after its time limit to stop and write its reply.
const STOP_TIME: Duration = Duration::from_secs(1);
const CONFIG_READ_LIMIT: usize = 1024 * 1024;

const NOT_ADMITTED: &str =
    "shell.scan answers modules and apps on this computer, not remote or mcp callers";
const PROJECT_FROM_SCOPE: Refusal = Refusal {
    code: "invalid_params",
    message: "The route's scope decides the project folder, so shell.scan does not accept project_root on this route.",
};
const PROJECT_PARAM_REQUIRED: Refusal = Refusal {
    code: PROJECT_REQUIRED.code,
    message: "Without a scope, shell.scan needs a project folder in params.project_root.",
};

/// Whether a management-route request asks for a scan. A request that also
/// names an operation another way is not one: such a name would be looked at
/// first and could reach something else.
pub(super) fn is_request(body: &Value) -> bool {
    body.get("op").and_then(Value::as_str) == Some(OPERATION)
        && body.get("name").is_none()
        && body.get("method").is_none()
}

/// Whether a route's harness label belongs to this computer and not to an MCP
/// client.
pub(super) fn local_harness(harness: &str) -> bool {
    !harness_forces_untrusted(harness)
        && !harness.starts_with("fed-")
        && !harness.starts_with("mcp:")
}

/// Whether a management route may open for `shell.scan` alone: the caller is a
/// module that this computer's daemon started itself. A flow's scope opens
/// only a flow route, so an ended or malformed one gets no route here.
pub(super) fn admits_bind(
    harness: &str,
    principal: Option<&Principal>,
    scope: Option<&ScopeStamp>,
) -> bool {
    matches!(principal, Some(Principal::Reserved { .. }))
        && local_harness(harness)
        && scope.is_none_or(|stamp| {
            stamp.attributes.flow_id.is_none() && !stamp.scope_ref.starts_with("flow:")
        })
}

/// The project folder of a management route, as the bind names it. The scope
/// stamp decides when the route has one. The folder is checked only when a
/// scan needs it, because that looks at the disk.
pub(super) fn route_folder(
    scope: Option<&ScopeStamp>,
    legacy_root: Option<PathBuf>,
) -> Option<PathBuf> {
    match scope {
        Some(stamp) => stamp.workdir.as_ref().map(PathBuf::from),
        None => legacy_root,
    }
}

fn admit(identity: &ManagementIdentity) -> Result<(), ErrorBody> {
    let admitted = matches!(
        identity.admission,
        ManagementAdmission::FirstParty | ManagementAdmission::ShellScanOnly
    ) && matches!(
        identity.principal,
        Some(Principal::Direct | Principal::Reserved { .. })
    ) && identity.harness.as_deref().is_none_or(local_harness);
    if admitted {
        Ok(())
    } else {
        Err(ErrorBody::new("route_not_admitted", NOT_ADMITTED))
    }
}

/// Where the settings of a project come from that AFT has not opened.
#[derive(Default)]
pub(super) struct SettingsSource {
    /// The settings the daemon approved. Without them AFT reads the files.
    approved: Option<ApprovedUser>,
    user_file: Option<PathBuf>,
}

impl SettingsSource {
    pub(super) fn new(
        session: Option<&settings::Session>,
        user_file: Option<&Path>,
        scope: Option<&ScopeStamp>,
    ) -> Self {
        let project = scope.and_then(|stamp| stamp.project_id.as_deref());
        Self {
            approved: session.map(|session| session.settings_for(project)),
            user_file: user_file.map(Path::to_path_buf),
        }
    }

    fn config(&self, root: &Path, harness: Option<&str>) -> Config {
        let tiers = match &self.approved {
            Some(approved) => vec![approved.snapshot()],
            None => {
                let project = crate::config_live::project_config_path(root);
                [
                    ("user", self.user_file.as_ref()),
                    ("project", Some(&project)),
                ]
                .into_iter()
                .filter_map(|(tier, path)| read_tier(tier, path?))
                .collect()
            }
        };
        let harness = harness.and_then(|harness| harness.parse().ok());
        let mut config =
            resolve_config_for_mode(&tiers, harness.as_ref(), ConfigMode::Subc(None)).config;
        config.project_root = Some(root.to_owned());
        config
    }
}

fn read_tier(tier: &str, path: &Path) -> Option<ConfigTier> {
    let file = std::fs::File::open(path).ok()?;
    let doc = crate::subc_config::read_bounded_config(file, CONFIG_READ_LIMIT).ok()?;
    Some(ConfigTier {
        tier: tier.to_owned(),
        source: path.display().to_string(),
        doc,
    })
}

struct Call {
    request: Request,
    caller: String,
    /// The folder of the route, not checked yet.
    folder: PathBuf,
    harness: Option<String>,
    settings: SettingsSource,
    executor: Arc<Executor>,
    storage: PathBuf,
    /// The shell the scan reads for, set when the scan starts.
    shell: OnceLock<Shell>,
}

impl Call {
    fn answer(&self) -> Result<Value, Refusal> {
        let shell = self.request.shell()?;
        let _ = self.shell.set(shell);
        let root = resolve_route_project_root(Some(&self.folder), None)
            .ok()
            .flatten()
            .filter(|root| root.is_dir())
            .ok_or(PROJECT_REQUIRED)?;
        let policy = self.policy(&root);
        self.request
            .reply(shell, &root, TIME_LIMIT, |operation, path| {
                policy
                    .capability_floor(operation, GrantKind::File, path)
                    .is_some()
            })
    }

    /// The rules for protected paths in the project at `root`, from its
    /// settings alone. Saved answers of a person can't lift these rules, so
    /// they aren't read.
    fn policy(&self, root: &Path) -> AccessPolicy {
        // Look an open project up; never open it for a scan.
        let open = ProjectRootId::from_path(root)
            .ok()
            .and_then(|root| self.executor.actor_context(&root));
        let config = match open {
            Some(project) => Config::clone(&project.config()),
            None => self.settings.config(root, self.harness.as_deref()),
        };
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        let roots = vec![aft_base::policy_path::policy_path(root)];
        AccessPolicy::from_config(&config, &self.storage, roots, &home)
    }
}

/// The turns of each caller. Callers are the person's own apps and modules,
/// so the map stays small.
static CALLERS: LazyLock<StdMutex<HashMap<String, Arc<Semaphore>>>> =
    LazyLock::new(Default::default);

async fn turn(caller: &str) -> Result<OwnedSemaphorePermit, Refusal> {
    let turns = {
        let mut callers = CALLERS.lock().unwrap_or_else(|error| error.into_inner());
        let turns = callers
            .entry(caller.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(TURNS)));
        Arc::clone(turns)
    };
    match tokio::time::timeout(TIME_LIMIT, turns.acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(BUSY),
    }
}

async fn run(call: Call) -> Response {
    const ID: &str = "management-shell-scan";
    let refused = |refusal: Refusal| Response::error(ID, refusal.code, refusal.message);
    let permit = match turn(&call.caller).await {
        Ok(permit) => permit,
        Err(refusal) => return refused(refusal),
    };
    let call = Arc::new(call);
    let scan = {
        let call = Arc::clone(&call);
        tokio::task::spawn_blocking(move || {
            // A scan that hangs in the file system keeps its turn, so a caller
            // can't fill the threads with such scans.
            let _permit = permit;
            call.answer()
        })
    };
    match tokio::time::timeout(TIME_LIMIT + STOP_TIME, scan).await {
        Ok(Ok(Ok(reply))) => Response::success(ID, reply),
        Ok(Ok(Err(refusal))) => refused(refusal),
        Ok(Err(error)) => Response::error(ID, "internal_error", error.to_string()),
        Err(_) => match call.shell.get() {
            Some(shell) => {
                Response::success(ID, call.request.unfinished_reply(*shell, &call.folder))
            }
            None => refused(BUSY),
        },
    }
}

/// Answer a `shell.scan` request off the frame loop.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn(
    tx: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    frame: &Frame,
    identity: &ManagementIdentity,
    body: &Value,
    executor: &Arc<Executor>,
    settings: SettingsSource,
    storage: &Path,
) {
    let admitted = admit(identity);
    let params = body.get("params").cloned().unwrap_or(Value::Null);
    let call = if identity.scope.is_some() && params.get("project_root").is_some() {
        Err(PROJECT_FROM_SCOPE)
    } else {
        Request::parse(params)
    }
    .and_then(|request| {
        let folder = if identity.scope.is_some() {
            identity.folder.clone().ok_or(PROJECT_REQUIRED)?
        } else {
            request
                .project_root()
                .map(Path::to_path_buf)
                .or_else(|| identity.folder.clone())
                .ok_or(PROJECT_PARAM_REQUIRED)?
        };
        Ok(Call {
            request,
            caller: principal_label(&identity.principal),
            folder,
            harness: identity.harness.clone(),
            settings,
            executor: Arc::clone(executor),
            storage: storage.to_owned(),
            shell: OnceLock::new(),
        })
    });
    let (tx, metrics, frame) = (tx.clone(), Arc::clone(metrics), frame.clone());
    let guard = ResponseTaskGuard::new(&metrics);
    tokio::spawn(async move {
        let _guard = guard;
        let sent = match (admitted, call) {
            (Err(error), _) => send_provider_error(&tx, &metrics, &frame, error).await,
            (Ok(()), Err(refusal)) => {
                let refused =
                    Response::error("management-shell-scan", refusal.code, refusal.message);
                send_management_response(&tx, &frame, OPERATION, refused, &metrics).await
            }
            (Ok(()), Ok(call)) => {
                let response = run(call).await;
                send_management_response(&tx, &frame, OPERATION, response, &metrics).await
            }
        };
        if let Err(error) = sent {
            log::warn!("{OPERATION}: could not queue the reply: {error}");
        }
    });
}

#[cfg(all(test, unix))]
mod tests;
