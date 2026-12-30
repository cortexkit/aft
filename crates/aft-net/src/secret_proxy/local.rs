//! Local git delivery admits only the call's verified remote-helper image.

use super::shared_socket::SharedSocket;
use super::ProxyError;
use crate::local_secret::caller::{CallSession, ProcessIdentity, VerifiedCaller};
use crate::local_secret::refusal::Program;
use crate::local_secret::trusted_binary::TrustedBinary;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;

pub struct LocalDelivery {
    session: Mutex<Option<CallSession>>,
    remote_https: Option<TrustedBinary>,
    rejected_git: Option<PathBuf>,
    /// Whether only the verified Git helper may open ports other than 443. The
    /// Windows sandbox keeps commands off the local network, and this proxy runs
    /// outside it. Git itself needs such ports for a company's own server.
    pub(super) guards_other_ports: bool,
    refusals: Mutex<crate::local_secret::refusal::RefusalLines>,
    pub(super) sources: Option<Arc<dyn super::GitApproval>>,
    pub(super) operations: tokio::sync::Mutex<Vec<super::git::Operation>>,
}

#[derive(Clone)]
pub(super) struct AcceptedPeer {
    caller: VerifiedCaller,
    socket: SharedSocket,
}

impl AcceptedPeer {
    pub(super) fn close(&self) {
        self.socket.close();
    }
}

/// Captured from the running remote helper, never the shell's command text.
/// Credential-bearing requests must recheck this caller against the call session.
#[derive(Clone, Debug)]
pub struct GitPeer {
    pub(crate) caller: VerifiedCaller,
    pub(crate) argv: Vec<String>,
    pub(crate) workdir: PathBuf,
    socket: SharedSocket,
}

impl GitPeer {
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    pub fn workdir(&self) -> &std::path::Path {
        &self.workdir
    }

    pub(crate) fn close(&self) {
        self.socket.close();
    }
}

impl LocalDelivery {
    pub fn new(remote_https: Option<TrustedBinary>) -> Self {
        Self {
            session: Mutex::new(None),
            remote_https,
            rejected_git: None,
            guards_other_ports: cfg!(windows),
            refusals: Mutex::new(crate::local_secret::refusal::RefusalLines::new()),
            sources: None,
            operations: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn with_sources(mut self, sources: Option<Arc<dyn super::GitApproval>>) -> Self {
        self.sources = sources;
        self
    }

    pub fn with_rejected_git(mut self, rejected_git: Option<PathBuf>) -> Self {
        self.rejected_git = rejected_git;
        self
    }

    #[cfg(all(test, unix))]
    pub(super) fn guard_other_ports(mut self, guard: bool) -> Self {
        self.guards_other_ports = guard;
        self
    }

    pub(super) fn armed(&self) -> bool {
        self.session.lock().is_some()
    }

    pub(super) fn call_session(&self) -> Option<CallSession> {
        self.session.lock().clone()
    }

    pub(super) fn generation_valid(&self) -> bool {
        let session = self.session.lock();
        session.as_ref().is_some_and(|session| {
            session
                .verify_session(session.leader().pid, Program::Git)
                .and_then(|caller| caller.recheck(session, Program::Git))
                .is_ok()
        })
    }

    pub(super) fn arm(&self, pid: u32) -> Result<(), ProxyError> {
        #[cfg(unix)]
        {
            let leader = ProcessIdentity::of_pid(pid, Program::Git)
                .map_err(|_| ProxyError::InvalidSession)?;
            let session = CallSession::new(leader, unsafe { libc::geteuid() }, Program::Git)
                .map_err(|_| ProxyError::InvalidSession)?;
            self.install(session)
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            Err(ProxyError::InvalidSession)
        }
    }

    #[cfg(windows)]
    pub(super) fn arm_job(
        &self,
        pid: u32,
        job: std::sync::Arc<crate::local_secret::windows_job::WindowsJob>,
    ) -> Result<(), ProxyError> {
        let leader =
            ProcessIdentity::of_pid(pid, Program::Git).map_err(|_| ProxyError::InvalidSession)?;
        let session = CallSession::with_job(leader, job, Program::Git)
            .map_err(|_| ProxyError::InvalidSession)?;
        self.install(session)
    }

    fn install(&self, session: CallSession) -> Result<(), ProxyError> {
        let mut slot = self.session.lock();
        if slot.is_some() {
            return Err(ProxyError::InvalidSession);
        }
        *slot = Some(session);
        Ok(())
    }

    pub(super) fn accept(
        &self,
        socket: tokio::net::TcpStream,
    ) -> Option<(SharedSocket, AcceptedPeer)> {
        let slot = self.session.lock();
        let Some(session) = slot.as_ref() else {
            tracing::warn!(
                "a program connected to a command's sign-in proxy before the command was registered"
            );
            return None;
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let caller = session
            .verify_session(
                super::peer::owner_pid(&socket, i32::try_from(session.leader().pid).ok()?)?,
                Program::Git,
            )
            .ok()?;
        let socket = SharedSocket::new(socket);
        #[cfg(windows)]
        let (client, server) = socket.ends();
        #[cfg(windows)]
        let caller = session
            .verify_tcp(client, server, Program::Git)
            .and_then(|caller| caller.recheck(session, Program::Git).map(|()| caller))
            .inspect_err(|_| {
                tracing::warn!(
                    code = %session.refused_tcp_step(client, server),
                    "a program connected to a command's sign-in proxy and could not be verified"
                );
            })
            .ok()?;
        #[cfg(not(windows))]
        caller.recheck(session, Program::Git).ok()?;
        let peer = AcceptedPeer {
            caller,
            socket: socket.clone(),
        };
        Some((socket, peer))
    }

    pub(super) fn git_peer(&self, accepted: &AcceptedPeer) -> Option<GitPeer> {
        let caller = &accepted.caller;
        let slot = self.session.lock();
        let session = slot.as_ref()?;
        let binary = self.remote_https.as_ref()?;
        caller.recheck(session, Program::Git).ok()?;
        caller.verify_image(binary, Program::Git).ok()?;
        let (argv, workdir) =
            crate::local_secret::process_arguments::process_arguments(caller.identity().pid)?;
        caller.verify_image(binary, Program::Git).ok()?;
        caller.recheck(session, Program::Git).ok()?;
        Some(GitPeer {
            caller: caller.clone(),
            argv,
            workdir,
            socket: accepted.socket.clone(),
        })
    }

    pub(crate) fn recheck(&self, peer: &GitPeer) -> bool {
        self.custody(&peer.caller, &peer.socket)
            && self
                .remote_https
                .as_ref()
                .is_some_and(|binary| peer.caller.verify_image(binary, Program::Git).is_ok())
    }

    pub(super) fn recheck_connection(&self, peer: &AcceptedPeer) -> bool {
        self.custody(&peer.caller, &peer.socket)
    }

    fn custody(&self, caller: &VerifiedCaller, socket: &SharedSocket) -> bool {
        let slot = self.session.lock();
        let Some(session) = slot.as_ref() else {
            return false;
        };
        caller.recheck(session, Program::Git).is_ok() && {
            let (client, server) = socket.ends();
            #[cfg(unix)]
            {
                super::peer::owner_pid_for(client, server, session.leader().pid as i32)
                    == Some(caller.identity().pid)
            }
            #[cfg(windows)]
            {
                session
                    .verify_tcp(client, server, Program::Git)
                    .is_ok_and(|current| current.identity() == caller.identity())
            }
        }
    }

    pub(super) fn unverified(&self) {
        self.refused(
            crate::local_secret::refusal::Refusal::SecretCallerUnverified {
                program: Program::Git,
            },
        );
    }

    pub(super) fn git_caller_refused(&self) {
        if let Some(path) = &self.rejected_git {
            self.refused(
                crate::local_secret::refusal::Refusal::GitInstallationUntrusted {
                    path: &path.to_string_lossy(),
                },
            );
        } else {
            self.unverified();
        }
    }

    pub(super) fn refused(&self, refusal: crate::local_secret::refusal::Refusal<'_>) {
        self.refusals.lock().push(refusal);
    }

    pub(super) fn status(&self) -> Vec<String> {
        self.refusals.lock().lines().to_vec()
    }
}
