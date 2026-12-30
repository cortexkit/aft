//! A task-owned entry to ask about one program start. The launch owner keeps
//! the returned listener and uses the same session identity as the SSH helper.

mod call;
mod client;
pub mod decision;
mod display;
mod environment;
mod launch;
pub mod queue;
pub mod results;
mod search_path;
mod shim_policy;
mod shim_script;
mod shims;
mod sudo_check;
mod supervisor;
mod target;
mod wire;

use super::helper::{Connection, Handler, HandlerFuture, Listener, Result};
use super::refusal::{Program, Refusal};
use crate::config::SandboxMode;
use crate::secret::{CallScopes, EligibilityForm};
use aft_github::gh_shim::live_owners::{DoorOwners, DOOR_OWNERS_CHANGED};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "test-support")]
pub use call::with_decision_for_test;
pub use call::{note_environment, scope, CallApproval};
pub(crate) use call::{CallDoor, EnvironmentOrigin};
pub use client::{run_client, ClientLaunch};
pub use display::{shown_call, too_long_line, ShowError};
pub use environment::{EnvironmentSources, OmittedNames, OutsideEnvironment};

/// A test can drop the server side without stopping the command's shell, as
/// happens when AFT exits while a shim is still waiting for its answer.
#[cfg(feature = "test-support")]
pub fn clone_transport_for_test(connection: &Connection) -> Result<std::os::unix::net::UnixStream> {
    connection.duplicate_door_stream()
}
pub(crate) use launch::DoorLaunch;
pub use shim_policy::should_ask;
pub(crate) use shims::is_task_shims;
pub use shims::{dispatch_managed_gh, dispatch_shim};
pub(crate) use supervisor::Receipt;
pub use supervisor::{run_supervisor, PreparedStart, SUPERVISOR_ARG};
pub(crate) use target::file_identity;
pub use target::{check_directory, FileIdentity, ProgramIdentity};
pub use wire::{
    read_reply, write_request, End, Environment, EnvironmentNames, Reply, Request, Stop, WriteError,
};

// Bound the entire read, not each read, so sending a byte at a time cannot keep
// an incomplete request (and its descriptors) alive for the life of the command.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub struct EligibleDoor {
    scopes: CallScopes,
    level: SandboxMode,
}

impl EligibleDoor {
    /// Both sudo routing and the shell launch consult the same admitted call.
    pub fn for_scoped_call(
        level: SandboxMode,
        remote: bool,
        pty: bool,
        has_secret_placeholder: bool,
    ) -> Option<Self> {
        CallDoor::current()?;
        Self::for_call(level, remote, pty, has_secret_placeholder)
    }

    pub fn for_call(
        level: SandboxMode,
        remote: bool,
        pty: bool,
        has_secret_placeholder: bool,
    ) -> Option<Self> {
        let (scopes, form) =
            super::eligibility::admitted(remote, pty, has_secret_placeholder).ok()?;
        match form {
            EligibilityForm::DirectHead | EligibilityForm::BoundCodemode => {
                Some(Self { scopes, level })
            }
            EligibilityForm::DirectWorker => None,
        }
    }

    pub fn scopes(&self) -> &CallScopes {
        &self.scopes
    }

    pub fn serves(&self, program: &str) -> bool {
        self.level != SandboxMode::Off || program == "sudo"
    }

    pub(crate) fn is_open(&self) -> bool {
        self.level == SandboxMode::Off
    }

    /// `start_environment` is the environment AFT prepared for this command,
    /// not an environment snapshot supplied by the requesting process.
    pub fn bind(self, start_environment: Environment, decision: Decision) -> io::Result<Listener> {
        self.bind_with_launch(start_environment, decision, None)
    }

    fn bind_with_launch(
        self,
        start_environment: Environment,
        decision: Decision,
        launch: Option<LaunchInventory>,
    ) -> io::Result<Listener> {
        Listener::bind_local(
            Program::Door,
            Arc::new(|_, _| Ok(())),
            self.handler_with_launch(start_environment, decision, launch),
        )
    }

    fn handler_with_launch(
        self,
        start_environment: Environment,
        decision: Decision,
        launch: Option<LaunchInventory>,
    ) -> Handler {
        let owned = Arc::new((self, start_environment, decision, launch));
        Arc::new(move |connection| {
            let owned = owned.clone();
            Box::pin(async move {
                let (eligibility, start, decision, launch) = &*owned;
                receive(connection, eligibility, start, decision, launch.as_ref()).await
            })
        })
    }
}

pub struct Descriptors {
    pub stdin: OwnedFd,
    pub stdout: OwnedFd,
    pub stderr: OwnedFd,
    pub working_directory: OwnedFd,
}

pub struct Start {
    pub request: Request,
    /// Final presence and permissible values, rebuilt against AFT's own snapshot.
    pub environment: EnvironmentNames,
    pub descriptors: Descriptors,
    /// The executable selected for this launch, never a path supplied by the shim.
    pub target: Option<LaunchTarget>,
    /// Daemon's ownership view before the question, for managed gh only.
    pub gh_owners: Option<DoorOwners>,
}

#[derive(Clone)]
pub struct LaunchTarget {
    pub executable: PathBuf,
    pub(crate) level: SandboxMode,
    pub(crate) result_storage: Arc<PathBuf>,
    pub task_id: Arc<str>,
    pub session_id: Arc<str>,
    pub scopes: Arc<CallScopes>,
    pub command_names: Arc<BTreeSet<OsString>>,
    pub queue: Arc<queue::CommandQueue>,
}

struct LaunchInventory {
    programs: BTreeMap<String, PathBuf>,
    result_storage: Arc<PathBuf>,
    policies: BTreeMap<String, aft_base::config::SandboxProgramPolicy>,
    task_id: Arc<str>,
    session_id: Arc<str>,
    scopes: Arc<CallScopes>,
    command_names: Arc<BTreeSet<OsString>>,
    queue: Arc<queue::CommandQueue>,
}

pub type Decision = Arc<dyn Fn(Start, Connection) -> HandlerFuture + Send + Sync>;

async fn receive(
    mut connection: Connection,
    eligibility: &EligibleDoor,
    start: &Environment,
    decision: &Decision,
    launch: Option<&LaunchInventory>,
) -> Result<()> {
    let read = tokio::time::timeout(REQUEST_TIMEOUT, wire::read_request(&mut connection)).await;
    let (mut request, descriptors) = match read {
        Ok(Ok(request)) => request,
        Ok(Err(wire::ReadError::Transport(error))) => return Err(error),
        Ok(Err(wire::ReadError::TooLarge)) => {
            return send_reply(
                &mut connection,
                &Reply::Refused {
                    reason: Stop::TooLong,
                },
            )
            .await;
        }
        Ok(Err(wire::ReadError::Malformed)) | Err(_) => {
            return send_reply(
                &mut connection,
                &Reply::Refused {
                    reason: Stop::Protocol,
                },
            )
            .await;
        }
    };

    let open_sudo = eligibility.level == SandboxMode::Off && request.program() == "sudo";
    if !eligibility.serves(request.program()) || request.open_sudo().is_some() != open_sudo {
        return send_reply(
            &mut connection,
            &Reply::Refused {
                reason: Stop::Protocol,
            },
        )
        .await;
    }
    send_reply(&mut connection, &Reply::Received).await?;
    let target = if let Some(launch) = launch {
        let Some(executable) = launch.programs.get(request.program()) else {
            return send_reply(
                &mut connection,
                &Reply::Refused {
                    reason: Stop::Protocol,
                },
            )
            .await;
        };
        let arguments: Vec<_> = request.arguments().map(OsStr::to_string_lossy).collect();
        if request.program() != "sudo"
            && !should_ask(request.program(), &arguments, &launch.policies)
        {
            return send_reply(&mut connection, &Reply::RunInside).await;
        }
        Some(LaunchTarget {
            executable: executable.clone(),
            level: eligibility.level,
            result_storage: launch.result_storage.clone(),
            task_id: launch.task_id.clone(),
            session_id: launch.session_id.clone(),
            scopes: launch.scopes.clone(),
            command_names: launch.command_names.clone(),
            queue: launch.queue.clone(),
        })
    } else {
        None
    };
    if let Err(error) = shown_call(&request, []) {
        return send_reply(
            &mut connection,
            &Reply::Refused {
                reason: error.reason(&request),
            },
        )
        .await;
    }
    let gh_owners = if request.program() == "gh" {
        // The sandboxed shim's routing isn't evidence of who owns the repo.
        // The approval shows the exact arguments it sent; compare our own owner view
        // across the wait for approval, not across the whole shell launch.
        let Some(owners) = DoorOwners::capture() else {
            return send_reply(
                &mut connection,
                &Reply::Refused {
                    reason: Stop::Line {
                        line: DOOR_OWNERS_CHANGED.into(),
                    },
                },
            )
            .await;
        };
        Some(owners)
    } else {
        None
    };
    let environment = request.refilter(start);
    let disconnected = connection.door_disconnected();
    let decide = decision(
        Start {
            request,
            environment,
            descriptors,
            target,
            gh_owners,
        },
        connection,
    );
    tokio::select! {
        biased;
        _ = disconnected => Ok(()),
        result = decide => result,
    }
}

pub async fn send_reply(connection: &mut Connection, reply: &Reply) -> Result<()> {
    let frame = wire::reply_frame(reply).map_err(|_| Refusal::SecretNotDelivered)?;
    connection.send(&frame).await
}

#[cfg(test)]
mod tests;
