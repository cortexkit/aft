//! A task-owned entry to ask about one program start. The launch owner keeps
//! the returned listener and uses the same session identity as the SSH helper.

mod client;
mod display;
mod environment;
mod supervisor;
mod target;
mod wire;

use super::helper::{Connection, Handler, HandlerFuture, Listener, Result};
use super::refusal::{Program, Refusal};
use crate::config::SandboxMode;
use crate::secret::{CallScopes, EligibilityForm};
use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

pub use client::{run_client, ClientLaunch};
pub use display::{shown_call, too_long_line, ShowError};
pub use environment::{EnvironmentSources, OmittedNames, OutsideEnvironment};
pub use supervisor::{run_supervisor, PreparedStart, SUPERVISOR_ARG};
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

    /// `start_environment` is the environment AFT prepared for this command,
    /// not an environment snapshot supplied by the requesting process.
    pub fn bind(self, start_environment: Environment, decision: Decision) -> io::Result<Listener> {
        Listener::bind_local(
            Program::Door,
            Arc::new(|_, _| Ok(())),
            self.handler(start_environment, decision),
        )
    }

    fn handler(self, start_environment: Environment, decision: Decision) -> Handler {
        let owned = Arc::new((self, start_environment, decision));
        Arc::new(move |connection| {
            let owned = owned.clone();
            Box::pin(async move {
                let (eligibility, start, decision) = &*owned;
                receive(connection, eligibility, start, decision).await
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
}

pub type Decision = Arc<dyn Fn(Start, Connection) -> HandlerFuture + Send + Sync>;

async fn receive(
    mut connection: Connection,
    eligibility: &EligibleDoor,
    start: &Environment,
    decision: &Decision,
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

    if !eligibility.serves(request.program()) {
        return send_reply(
            &mut connection,
            &Reply::Refused {
                reason: Stop::Protocol,
            },
        )
        .await;
    }
    send_reply(&mut connection, &Reply::Received).await?;
    if let Err(error) = shown_call(&request, []) {
        return send_reply(
            &mut connection,
            &Reply::Refused {
                reason: error.reason(&request),
            },
        )
        .await;
    }
    let environment = request.refilter(start);
    decision(
        Start {
            request,
            environment,
            descriptors,
        },
        connection,
    )
    .await
}

pub async fn send_reply(connection: &mut Connection, reply: &Reply) -> Result<()> {
    let frame = wire::reply_frame(reply).map_err(|_| Refusal::SecretNotDelivered)?;
    connection.send(&frame).await
}

#[cfg(test)]
mod tests;
