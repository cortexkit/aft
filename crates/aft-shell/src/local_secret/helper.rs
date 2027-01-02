//! Task-owned transports. Program owners supply protocol and caller-image checks;
//! the transport never exposes an unchecked output descriptor to a handler.

#[cfg(target_os = "linux")]
use super::announced;
use super::caller::{CallSession, ProcessIdentity, VerifiedCaller};
use super::refusal::{Program, Refusal};
#[cfg(windows)]
use super::windows_job::CallCapability;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

pub type Result<T> = std::result::Result<T, Refusal<'static>>;
pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
pub type Handler = Arc<dyn Fn(Connection) -> HandlerFuture + Send + Sync>;
/// Runs before the handler and immediately before each write. Sudo must check
/// the helper image and its expected parent's pid and start time here.
pub type CallerCheck = Arc<dyn Fn(&VerifiedCaller, &CallSession) -> Result<()> + Send + Sync>;

fn unverified(program: Program) -> Refusal<'static> {
    Refusal::SecretCallerUnverified { program }
}

struct Gate {
    active: bool,
    session: Option<CallSession>,
}

struct Shared {
    gate: Mutex<Gate>,
    stop: watch::Sender<bool>,
    program: Program,
    check: CallerCheck,
    #[cfg(unix)]
    directory: PathBuf,
    #[cfg(unix)]
    preserve_endpoint: std::sync::atomic::AtomicBool,
    #[cfg(unix)]
    armed: watch::Sender<bool>,
    #[cfg(test)]
    logs: Arc<Mutex<Vec<String>>>,
}

impl Shared {
    fn revoke(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        gate.active = false;
        self.stop.send_replace(true);
        #[cfg(unix)]
        if !self
            .preserve_endpoint
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let _ = std::fs::remove_file(self.directory.join("agent.sock"));
            let _ = std::fs::remove_file(self.directory.join("owner.json"));
            let _ = std::fs::remove_dir(&self.directory);
        }
    }

    fn check(&self, gate: &Gate, caller: &VerifiedCaller) -> Result<()> {
        let session = gate
            .session
            .as_ref()
            .ok_or_else(|| unverified(self.program))?;
        if !gate.active {
            return Err(unverified(self.program));
        }
        if ProcessIdentity::of_pid(session.leader().pid, self.program)? != session.leader() {
            return Err(unverified(self.program));
        }
        caller.recheck(session, self.program)?;
        (self.check)(caller, session)
    }

    fn leader_live(&self) -> bool {
        let gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        gate.active
            && gate.session.as_ref().is_none_or(|session| {
                let leader = session.leader();
                ProcessIdentity::of_pid(leader.pid, self.program).ok() == Some(leader)
                    && session.verify_session(leader.pid, self.program).is_ok()
            })
    }
}

/// Transfer this owner to the registry before replying, including for background
/// calls. Dropping it, explicit cancellation, or a dead/reused leader revokes all
/// open connections. Revocation is synchronous with respect to delivery.
pub struct Listener {
    shared: Arc<Shared>,
    endpoint: PathBuf,
    /// What the sandbox launcher gets, so that it can announce connections to the
    /// endpoint. Kept until the command has started.
    #[cfg(target_os = "linux")]
    launchers_end: Mutex<Option<std::os::fd::OwnedFd>>,
    #[cfg(target_os = "linux")]
    announced_inbox: tokio::sync::mpsc::Sender<announced::Announced>,
    #[cfg(windows)]
    capability: Option<Arc<CallCapability>>,
    #[cfg(unix)]
    inherited: UnixDescriptors,
}

#[cfg(unix)]
#[derive(Default)]
struct UnixDescriptors {
    listener: Option<std::os::fd::OwnedFd>,
    #[cfg(target_os = "linux")]
    announced: Mutex<Option<std::os::fd::OwnedFd>>,
    #[cfg(target_os = "linux")]
    router_stop: Mutex<Option<watch::Sender<bool>>>,
}

impl Listener {
    pub(crate) fn bind_local(
        program: Program,
        check: CallerCheck,
        handler: Handler,
        #[cfg(windows)] capability: Option<Arc<CallCapability>>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let parent = {
            let root = local_secret_temp_root()?;
            static CLEANUP: std::sync::Once = std::sync::Once::new();
            // Sweep only when binding a helper, not on ordinary launches.
            CLEANUP.call_once(|| {
                cleanup_dead_in(&root);
            });
            root
        };
        #[cfg(windows)]
        let parent = PathBuf::new();
        Self::bind_for_call(
            &parent,
            program,
            check,
            handler,
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            capability,
        )
    }

    /// Bind before spawn; connections are refused until `arm` records the actual
    /// spawned session. No ssh executable is resolved or probed during setup.
    pub fn bind(
        parent: &Path,
        program: Program,
        check: CallerCheck,
        handler: Handler,
    ) -> io::Result<Self> {
        Self::bind_for_call(
            parent,
            program,
            check,
            handler,
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            None,
        )
    }

    fn bind_for_call(
        parent: &Path,
        program: Program,
        check: CallerCheck,
        handler: Handler,
        #[cfg(unix)] inherited_sockets: Option<Vec<std::os::fd::OwnedFd>>,
        #[cfg(windows)] capability: Option<Arc<CallCapability>>,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let name = format!("aft-secret-{:032x}", u128::from_le_bytes(random));
        #[cfg(unix)]
        let restoring = inherited_sockets.is_some();
        #[cfg(unix)]
        let (endpoint, directory, server, inherited_channel) = if let Some(mut sockets) =
            inherited_sockets
        {
            use std::os::unix::net::UnixListener;
            if sockets.is_empty() || sockets.len() > if cfg!(target_os = "linux") { 2 } else { 1 } {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let listener = UnixListener::from(sockets.remove(0));
            let endpoint = listener
                .local_addr()?
                .as_pathname()
                .ok_or(io::ErrorKind::InvalidData)?
                .to_path_buf();
            let directory = endpoint
                .parent()
                .ok_or(io::ErrorKind::InvalidData)?
                .to_path_buf();
            if endpoint.file_name() != Some(std::ffi::OsStr::new("agent.sock"))
                || directory.parent() != Some(parent)
                || !directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("aft-secret-"))
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            listener.set_nonblocking(true)?;
            (
                endpoint,
                directory,
                Server::from_std(listener)?,
                sockets.pop(),
            )
        } else {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            if !parent.is_absolute() {
                return Err(io::Error::other("helper parent must be absolute"));
            }
            let directory = parent.join(name);
            std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
            let endpoint = directory.join("agent.sock");
            let bound = tokio::net::UnixListener::bind(&endpoint).and_then(|server| {
                std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))?;
                Ok(server)
            });
            let server = match bound {
                Ok(server) => server,
                Err(error) => {
                    let _ = std::fs::remove_file(&endpoint);
                    let _ = std::fs::remove_dir(&directory);
                    return Err(error);
                }
            };
            if let Err(error) = write_owner(&directory) {
                let _ = std::fs::remove_file(&endpoint);
                let _ = std::fs::remove_file(directory.join("owner.json"));
                let _ = std::fs::remove_dir(&directory);
                return Err(error);
            }
            (endpoint, directory, server, None)
        };
        #[cfg(unix)]
        let inherited_listener = {
            use std::os::fd::AsFd;
            server.as_fd().try_clone_to_owned().ok()
        };
        #[cfg(target_os = "linux")]
        let (announced_inbox, routed) = tokio::sync::mpsc::channel(32);
        #[cfg(unix)]
        let server = Doors {
            server,
            #[cfg(unix)]
            restoring,
            #[cfg(target_os = "linux")]
            announced: None,
            #[cfg(target_os = "linux")]
            routed,
        };
        // SSH-only launches retain their original channel; launches with a
        // program door use a separate indexed channel for both listeners.
        #[cfg(target_os = "linux")]
        let (server, launchers_end) = if let Some(inherited_channel) = inherited_channel {
            let announced = Some(announced::Channel::from_descriptor(inherited_channel)?);
            (
                Doors {
                    announced,
                    ..server
                },
                None,
            )
        } else if program == Program::Ssh && !restoring {
            let (channel, launchers_end) = announced::channel()?;
            let announced = Some(channel);
            (
                Doors {
                    announced,
                    ..server
                },
                Some(launchers_end),
            )
        } else {
            (server, None)
        };
        #[cfg(target_os = "linux")]
        let inherited_channel = server
            .announced
            .as_ref()
            .and_then(announced::Channel::duplicate);
        #[cfg(all(unix, not(target_os = "linux")))]
        let _ = inherited_channel;
        #[cfg(windows)]
        let (endpoint, server) = {
            let _ = parent;
            let endpoint = PathBuf::from(format!(r"\\.\pipe\{name}"));
            let server = pipe(&endpoint, capability.as_deref())?;
            (endpoint, server)
        };
        let (stop, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            gate: Mutex::new(Gate {
                active: true,
                session: None,
            }),
            stop,
            program,
            check,
            #[cfg(unix)]
            directory,
            #[cfg(unix)]
            preserve_endpoint: std::sync::atomic::AtomicBool::new(false),
            #[cfg(unix)]
            armed: watch::channel(false).0,
            #[cfg(test)]
            logs: Arc::new(Mutex::new(Vec::new())),
        });
        let worker = shared.clone();
        #[cfg(all(not(test), feature = "test-support"))]
        let follow_capture = aft_base::logging::capture_follower();
        #[cfg(windows)]
        let (worker_endpoint, worker_capability) = (endpoint.clone(), capability.clone());
        #[cfg(windows)]
        let closing = endpoint.clone();
        drop(_entered);
        if let Err(error) = std::thread::Builder::new()
            .name("aft-secret-listener".into())
            .spawn(move || {
                #[cfg(unix)]
                let serve = serve(server, worker.clone(), handler);
                #[cfg(windows)]
                let serve = serve(
                    server,
                    worker.clone(),
                    handler,
                    worker_endpoint,
                    worker_capability,
                );
                #[cfg(windows)]
                let serve = async {
                    serve.await;
                    pipe_closed(&closing).await;
                };
                #[cfg(test)]
                crate::logging::capture_log_lines_into(worker.logs.clone(), || {
                    runtime.block_on(serve)
                });
                #[cfg(all(not(test), feature = "test-support"))]
                follow_capture();
                #[cfg(not(test))]
                runtime.block_on(serve);
                worker.revoke();
            })
        {
            shared.revoke();
            return Err(error);
        }
        Ok(Self {
            shared,
            endpoint,
            #[cfg(target_os = "linux")]
            launchers_end: Mutex::new(launchers_end),
            #[cfg(target_os = "linux")]
            announced_inbox,
            #[cfg(windows)]
            capability,
            #[cfg(unix)]
            inherited: UnixDescriptors {
                listener: inherited_listener,
                #[cfg(target_os = "linux")]
                announced: Mutex::new(inherited_channel),
                #[cfg(target_os = "linux")]
                router_stop: Mutex::new(None),
            },
        })
    }

    /// The capability this call's sandbox needs to open the pipe.
    #[cfg(windows)]
    pub(crate) fn capability(&self) -> Option<Arc<CallCapability>> {
        self.capability.clone()
    }

    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    #[cfg(unix)]
    pub(crate) fn restore_ssh(
        sockets: Vec<std::os::fd::OwnedFd>,
        handler: Handler,
    ) -> io::Result<Self> {
        Self::bind_for_call(
            &local_secret_temp_root()?,
            Program::Ssh,
            Arc::new(|_, _| Ok(())),
            handler,
            Some(sockets),
        )
    }

    #[cfg(unix)]
    pub(crate) fn retain_for_reader(&self, pid: u32) -> io::Result<Vec<std::os::fd::OwnedFd>> {
        let listener = self
            .inherited
            .listener
            .as_ref()
            .ok_or(io::ErrorKind::NotFound)?;
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut sockets = vec![listener.try_clone()?];
        #[cfg(target_os = "linux")]
        if let Some(channel) = self
            .inherited
            .announced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            sockets.push(channel.try_clone()?);
        }
        write_owner_for(&self.shared.directory, pid)?;
        Ok(sockets)
    }

    #[cfg(unix)]
    pub(crate) fn detach_for_reader(&self) {
        self.shared
            .preserve_endpoint
            .store(true, std::sync::atomic::Ordering::Release);
        #[cfg(target_os = "linux")]
        if let Some(stop) = self
            .inherited
            .router_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            stop.send_replace(true);
        }
        self.revoke();
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn retain_routed_channel(
        &self,
        copy: Option<std::os::fd::OwnedFd>,
        stop: watch::Sender<bool>,
    ) {
        *self
            .inherited
            .router_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(stop);
        *self
            .inherited
            .announced
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = copy;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn announced_inbox(&self) -> tokio::sync::mpsc::Sender<announced::Announced> {
        self.announced_inbox.clone()
    }

    #[cfg(all(target_os = "linux", feature = "test-support"))]
    #[doc(hidden)]
    pub fn announced_channel_for_test(listeners: &[&Self]) -> io::Result<std::os::fd::OwnedFd> {
        announced::route(
            listeners
                .iter()
                .map(|listener| listener.announced_inbox())
                .collect(),
        )
    }

    /// A copy of the channel's end for the sandbox launcher of this call, before the
    /// command has started.
    #[cfg(target_os = "linux")]
    pub(crate) fn launchers_end(&self) -> Option<std::os::fd::OwnedFd> {
        let end = self.launchers_end.lock().unwrap_or_else(|p| p.into_inner());
        end.as_ref()?.try_clone().ok()
    }

    /// Without this copy, AFT sees the channel's end when the command has ended.
    #[cfg(target_os = "linux")]
    fn drop_launchers_end(&self) {
        let mut end = self.launchers_end.lock().unwrap_or_else(|p| p.into_inner());
        end.take();
    }

    pub fn arm(&self, session: CallSession) -> Result<()> {
        #[cfg(target_os = "linux")]
        self.drop_launchers_end();
        let mut gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !gate.active || gate.session.is_some() {
            return Err(unverified(self.shared.program));
        }
        let leader = session.leader();
        if ProcessIdentity::of_pid(leader.pid, self.shared.program)? != leader {
            return Err(unverified(self.shared.program));
        }
        session.verify_session(leader.pid, self.shared.program)?;
        gate.session = Some(session);
        #[cfg(unix)]
        self.shared.armed.send_replace(true);
        Ok(())
    }

    pub fn revoke(&self) {
        #[cfg(target_os = "linux")]
        self.drop_launchers_end();
        self.shared.revoke();
    }

    /// Call only on an admitted call, after rejecting per-call reserved names.
    pub fn inject_agent_environment(&self, environment: &mut HashMap<String, String>) {
        environment.insert(
            "SSH_AUTH_SOCK".into(),
            self.endpoint.to_string_lossy().into_owned(),
        );
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// A short base keeps the longest managed socket path to 87 bytes on macOS,
/// within the 104-byte address buffer even with a terminating NUL.
#[cfg(unix)]
pub fn socket_parent() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/private/tmp")
    }
    #[cfg(not(target_os = "macos"))]
    {
        PathBuf::from("/tmp")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn is_local_agent_directory(path: &Path) -> bool {
    let Ok(parent) = local_secret_temp_root() else {
        return false;
    };
    path.parent() == Some(parent.as_path())
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("aft-secret-"))
            .is_some_and(|suffix| {
                suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
}

#[cfg(unix)]
pub(crate) fn local_secret_temp_root() -> io::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let path = socket_parent().join(format!("aft-secret-{uid:x}"));
    ensure_private_root(&path, uid)?;
    Ok(path)
}

#[cfg(unix)]
fn ensure_private_root(path: &Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if let Err(error) = std::fs::DirBuilder::new().mode(0o700).create(path) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local secret temp root must be a private directory owned by this user",
        ));
    }
    Ok(())
}

#[cfg(unix)]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    v: u8,
    pid: u32,
    start_time: u64,
}

#[cfg(unix)]
fn write_owner(directory: &Path) -> io::Result<()> {
    // The daemon need not have a session leader visible in its PID namespace.
    // Record its birth time without the call-session checks required of clients.
    write_owner_for(directory, std::process::id())
}

#[cfg(unix)]
fn write_owner_for(directory: &Path, pid: u32) -> io::Result<()> {
    let start_time = crate::process_identity::process_start_time_ms(pid)
        .ok_or_else(|| io::Error::other("helper owner unavailable"))?;
    let bytes = serde_json::to_vec(&Owner {
        v: 1,
        pid,
        start_time,
    })?;
    crate::private_storage::write(&directory.join("owner.json"), bytes)
}

#[cfg(unix)]
const MAX_CLEANUP_ENTRIES: usize = 10_000;
#[cfg(unix)]
const MAX_CLEANUP_DURATION: Duration = Duration::from_secs(2);

#[cfg(unix)]
#[derive(Debug, Default)]
struct CleanupReport {
    entries_examined: usize,
    directories_removed: usize,
    stopped_early: bool,
}

#[cfg(unix)]
fn cleanup_dead_in(parent: &Path) -> CleanupReport {
    let report = cleanup_dead_entries(parent);
    if report.directories_removed > 0 || report.stopped_early {
        crate::slog_info!(
            "local secret socket cleanup: entries_examined={} directories_removed={} stopped_early={}",
            report.entries_examined,
            report.directories_removed,
            report.stopped_early
        );
    }
    report
}

#[cfg(unix)]
fn cleanup_dead_entries(parent: &Path) -> CleanupReport {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let started = std::time::Instant::now();
    let mut report = CleanupReport::default();
    let Ok(mut entries) = std::fs::read_dir(parent) else {
        report.stopped_early = true;
        return report;
    };
    let uid = unsafe { libc::geteuid() };
    loop {
        // Bound iterator advancement, including errors and unmatched entries.
        if report.entries_examined >= MAX_CLEANUP_ENTRIES
            || started.elapsed() >= MAX_CLEANUP_DURATION
        {
            report.stopped_early = true;
            break;
        }
        let Some(entry) = entries.next() else {
            break;
        };
        report.entries_examined += 1;
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if crate::bash_background::secret_handover::stale_alias(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        let Some(suffix) = name
            .to_str()
            .and_then(|name| name.strip_prefix("aft-secret-"))
        else {
            continue;
        };
        if suffix.len() != 32 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
            continue;
        }
        let record = path.join("owner.json");
        let Ok(metadata) = std::fs::symlink_metadata(&record) else {
            continue;
        };
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.mode() & 0o777 != 0o600
            || metadata.len() > 1024
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&record) else {
            continue;
        };
        let Ok(owner) = serde_json::from_slice::<Owner>(&bytes) else {
            continue;
        };
        if owner.v != 1 || owner.pid == 0 || owner.start_time == 0 {
            continue;
        }
        let dead = match crate::process_identity::process_start_time_ms(owner.pid) {
            Some(start_time) => start_time != owner.start_time,
            None => i32::try_from(owner.pid).ok().is_some_and(|pid| {
                (unsafe { libc::kill(pid, 0) }) == -1
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }),
        };
        if !dead {
            continue;
        }
        let socket = path.join("agent.sock");
        match std::fs::symlink_metadata(&socket) {
            Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == uid => {
                if std::fs::remove_file(&socket).is_err() {
                    continue;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => continue,
        }
        let _ = std::fs::remove_file(&record);
        if std::fs::remove_dir(&path).is_ok() {
            report.directories_removed += 1;
        }
    }
    report
}

#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(unix)]
type Server = tokio::net::UnixListener;
#[cfg(windows)]
type Server = Stream;

#[cfg(windows)]
fn pipe(endpoint: &Path, capability: Option<&CallCapability>) -> io::Result<Server> {
    let pipe = super::windows_job::create_helper_pipe(endpoint.as_os_str(), capability)?;
    pipe_from_handle(pipe)
}

#[cfg(windows)]
fn pipe_from_handle(pipe: std::os::windows::io::OwnedHandle) -> io::Result<Server> {
    use std::os::windows::io::IntoRawHandle;
    // The confinement module creates a user-only, overlapped named pipe.
    unsafe { Server::from_raw_handle(pipe.into_raw_handle()) }
}

/// The two ways to the agent of a call.
#[cfg(unix)]
struct Doors {
    server: Server,
    #[cfg(unix)]
    restoring: bool,
    /// Connections that the sandbox launcher passes on instead of making them.
    #[cfg(target_os = "linux")]
    announced: Option<announced::Channel>,
    #[cfg(target_os = "linux")]
    routed: tokio::sync::mpsc::Receiver<announced::Announced>,
}

/// A connection whose other end isn't verified yet.
#[cfg(unix)]
enum Arrival {
    /// The kernel names the process at the other end.
    Direct(Stream),
    #[cfg(target_os = "linux")]
    Announced(announced::Announced),
    #[cfg(target_os = "linux")]
    Refused(Refusal<'static>),
}

#[cfg(unix)]
impl Doors {
    /// `None` when the listener can't go on. Nothing is lost if the caller stops
    /// waiting for this.
    async fn next(&mut self, #[allow(unused)] program: Program) -> Option<Arrival> {
        #[cfg(target_os = "linux")]
        {
            return tokio::select! {
                accepted = self.server.accept() => accepted.ok().map(|(stream, _)| Arrival::Direct(stream)),
                Some(routed) = self.routed.recv() => Some(Arrival::Announced(routed)),
                announced = async {
                    match &mut self.announced {
                        Some(channel) => loop {
                            let next = channel.next(program).await;
                            if !self.restoring || !matches!(&next, Ok(passed) if passed.index != 0) {
                                break next;
                            }
                        },
                        None => std::future::pending().await,
                    }
                } => Some(announced.map_or_else(Arrival::Refused, Arrival::Announced)),
            };
        }
        #[cfg(not(target_os = "linux"))]
        {
            let accepted = self.server.accept().await;
            accepted.ok().map(|(stream, _)| Arrival::Direct(stream))
        }
    }
}

#[cfg(unix)]
impl Shared {
    /// Judge whoever is at the other end, whichever way the connection came.
    fn admit(self: &Arc<Self>, arrival: Arrival) -> Result<Connection> {
        let gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        let session = gate
            .session
            .as_ref()
            .ok_or_else(|| unverified(self.program))?;
        let connection = |stream, caller| Connection {
            stream: Arc::new(stream),
            shared: self.clone(),
            caller,
            #[cfg(target_os = "linux")]
            process: None,
            stop: self.stop.subscribe(),
            closed: false,
        };
        let connection = match arrival {
            Arrival::Direct(stream) => {
                let caller = session.verify_peer(&stream, self.program)?;
                connection(stream, caller)
            }
            #[cfg(target_os = "linux")]
            Arrival::Announced(announced) => {
                let caller = session.verify_session(announced.pid, self.program)?;
                announced
                    .stream
                    .set_nonblocking(true)
                    .map_err(|_| unverified(self.program))?;
                let stream =
                    Stream::from_std(announced.stream).map_err(|_| unverified(self.program))?;
                Connection {
                    process: Some(announced.process),
                    ..connection(stream, caller)
                }
            }
            #[cfg(target_os = "linux")]
            Arrival::Refused(refusal) => return Err(refusal),
        };
        connection.check(&gate)?;
        Ok(connection)
    }
}

#[cfg(unix)]
async fn serve(mut doors: Doors, shared: Arc<Shared>, handler: Handler) {
    let mut stop = shared.stop.subscribe();
    #[cfg(unix)]
    if doors.restoring {
        let mut armed = shared.armed.subscribe();
        let ready = tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => false,
            ready = armed.wait_for(|armed| *armed) => ready.is_ok(),
        };
        if !ready {
            return;
        }
    }
    let mut tasks = tokio::task::JoinSet::new();
    let mut timer = tokio::time::interval(LEADER_LOOK);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = timer.tick() => if !shared.leader_live() { break; },
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            arrival = doors.next(shared.program) => {
                let Some(arrival) = arrival else { break; };
                match shared.admit(arrival) {
                    Ok(connection) => {
                        let handler = handler.clone();
                        let program = shared.program;
                        tasks.spawn(async move {
                            if let Err(refusal) = handler(connection).await { audit(program, refusal); }
                        });
                    }
                    Err(refusal) => audit(shared.program, refusal),
                }
            }
        }
    }
    shared.revoke();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

#[cfg(windows)]
async fn serve(
    mut server: Server,
    shared: Arc<Shared>,
    handler: Handler,
    endpoint: PathBuf,
    capability: Option<Arc<CallCapability>>,
) {
    let mut stop = shared.stop.subscribe();
    let mut timer = tokio::time::interval(LEADER_LOOK);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = timer.tick() => if !shared.leader_live() { break; },
            connected = server.connect() => if connected.is_err() { break; } else {
                // Never reuse an overlapped handle: a read or error from its
                // previous peer can still be queued. Keep at least one instance
                // open while installing the next listener under the same name.
                let Some(next) = next_pipe(&endpoint, capability.as_deref(), &shared, &mut stop).await else { break; };
                let connected = Arc::new(std::mem::replace(&mut server, next));
                let verified = {
                    let gate = shared.gate.lock().unwrap_or_else(|error| error.into_inner());
                    gate.session.as_ref().ok_or_else(|| unverified(shared.program)).and_then(|session| {
                        let caller = session.verify_pipe(connected.as_ref(), shared.program)?;
                        shared.check(&gate, &caller)?;
                        Ok(caller)
                    })
                };
                if let Ok(caller) = verified {
                    let connection = Connection { stream: connected.clone(), shared: shared.clone(), caller, stop: shared.stop.subscribe(), closed: false };
                    let future = handler(connection);
                    tokio::pin!(future);
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => return,
                            _ = timer.tick() => if !shared.leader_live() { shared.revoke(); return; },
                            result = &mut future => {
                                if let Err(refusal) = result { audit(shared.program, refusal); }
                                break;
                            }
                        }
                    }
                    if !wait_for_client_close(&connected, &mut stop).await { return; }
                } else if let Err(refusal) = verified { audit(shared.program, refusal); }
                // Disconnect now so a canceled overlapped operation cannot
                // keep the refused peer waiting for Tokio to drop the handle.
                let _ = connected.disconnect();
            }
        }
    }
    shared.revoke();
}

/// Wait until Windows has removed the pipe, for at most a second. A dropped
/// server first cancels its pending read or connect, and Mio closes the handle
/// only when the runtime sees that cancellation. A runtime that ends before it
/// would keep the pipe open for as long as AFT runs.
#[cfg(windows)]
async fn pipe_closed(endpoint: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    let name: Vec<u16> = endpoint.as_os_str().encode_wide().chain([0]).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    // SAFETY: `name` ends with a zero and lives through the call. Without a
    // free instance the call returns after the one millisecond.
    while unsafe { windows_sys::Win32::System::Pipes::WaitNamedPipeW(name.as_ptr(), 1) } != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32)
    {
        if tokio::time::Instant::now() >= deadline {
            crate::slog_debug!("local secret helper: its pipe is still open after a second");
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[cfg(windows)]
async fn next_pipe(
    endpoint: &Path,
    capability: Option<&CallCapability>,
    shared: &Shared,
    stop: &mut watch::Receiver<bool>,
) -> Option<Server> {
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    let deadline = tokio::time::Instant::now() + SYNC_SEND_TIMEOUT;
    loop {
        if *stop.borrow() || !shared.leader_live() {
            return None;
        }
        match super::windows_job::create_next_helper_pipe(endpoint.as_os_str(), capability)
            .and_then(pipe_from_handle)
        {
            Ok(pipe) => return Some(pipe),
            // Mio may retain a closed instance until its cancellation completes.
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::select! {
                    _ = stop.changed() => return None,
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {},
                }
            }
            Err(error) => {
                crate::slog_debug!("local secret helper could not create the next pipe: {error}");
                return None;
            }
        }
    }
}

/// Disconnecting a named pipe discards reply bytes the client has not read yet,
/// so a slow client would lose an answer the handler already wrote. Before
/// disconnecting, wait for the client to close its end, discarding anything it
/// still sends, for at most the delivery deadline. Returns false when the
/// listener is stopping.
#[cfg(windows)]
async fn wait_for_client_close(server: &Stream, stop: &mut watch::Receiver<bool>) -> bool {
    let deadline = tokio::time::sleep(SYNC_SEND_TIMEOUT);
    tokio::pin!(deadline);
    let mut discard = [0u8; 4096];
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return false,
            _ = &mut deadline => return true,
            ready = server.readable() => {
                if ready.is_err() {
                    return true;
                }
                match server.try_read(&mut discard) {
                    Ok(0) => return true,
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    // A closed client reports a broken pipe.
                    Err(_) => return true,
                }
            }
        }
    }
}

fn audit(program: Program, refusal: Refusal<'_>) {
    crate::slog_debug!(
        "local secret helper program={} code={}",
        program.as_str(),
        refusal.code()
    );
}

pub struct Connection {
    stream: Arc<Stream>,
    shared: Arc<Shared>,
    caller: VerifiedCaller,
    /// The announced process itself, a pidfd. Its number could name another one later.
    #[cfg(target_os = "linux")]
    process: Option<std::os::fd::OwnedFd>,
    stop: watch::Receiver<bool>,
    closed: bool,
}

impl Connection {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn door_disconnected(&self) -> impl Future<Output = ()> + use<> {
        let stream = self.stream.clone();
        let mut stop = self.stop.clone();
        async move {
            // This only withdraws a card that nobody waits for any more; a start
            // checks the connection itself. A card can stay open for hours.
            let mut probe = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = probe.tick() => {
                        if !door_peer_connected(&stream) { break; }
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    pub(super) fn duplicate_door_stream(&self) -> Result<std::os::unix::net::UnixStream> {
        use std::os::fd::AsFd;
        self.while_door_live(|| self.stream.as_fd().try_clone_to_owned().map(Into::into))
            .map_err(|_| Refusal::SecretNotDelivered)
    }

    #[cfg(unix)]
    pub(crate) fn while_door_live<T>(
        &self,
        action: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.shared.program != Program::Door {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.check(&gate)
            .map_err(|_| io::ErrorKind::PermissionDenied)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !door_peer_connected(&self.stream) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        action()
    }

    pub fn caller(&self) -> &VerifiedCaller {
        &self.caller
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn receive_with_descriptors(
        &mut self,
        bytes: &mut [u8],
    ) -> Result<super::ancillary::Received> {
        use std::os::fd::AsRawFd;

        loop {
            if self.closed || *self.stop.borrow() {
                return Err(Refusal::SecretNotDelivered);
            }
            let result = tokio::select! {
                biased;
                _ = self.stop.changed() => return Err(unverified(self.shared.program)),
                result = self.stream.async_io(tokio::io::Interest::READABLE, || {
                    super::ancillary::receive(self.stream.as_raw_fd(), bytes)
                }) => result,
            };
            match result {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                _ => return result.map_err(|_| Refusal::SecretNotDelivered),
            }
        }
    }

    /// The call's checks, and then whether an announced process still lives. In this
    /// order, because the checks read `/proc` by its number.
    fn check(&self, gate: &Gate) -> Result<()> {
        self.shared.check(gate, &self.caller)?;
        #[cfg(target_os = "linux")]
        if self
            .process
            .as_ref()
            .is_some_and(|process| !announced::lives(process))
        {
            return Err(unverified(self.shared.program));
        }
        Ok(())
    }

    pub async fn read_exact(&mut self, bytes: &mut [u8]) -> Result<()> {
        if self.closed {
            return Err(Refusal::SecretNotDelivered);
        }
        let mut bytes = bytes;
        while !bytes.is_empty() {
            if *self.stop.borrow() {
                return Err(unverified(self.shared.program));
            }
            tokio::select! {
                biased;
                _ = self.stop.changed() => return Err(unverified(self.shared.program)),
                ready = self.stream.readable() => ready.map_err(|_| Refusal::SecretNotDelivered)?,
            }
            match self.stream.try_read(bytes) {
                Ok(0) => return Err(Refusal::SecretNotDelivered),
                Ok(read) => bytes = &mut bytes[read..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(Refusal::SecretNotDelivered),
            }
        }
        Ok(())
    }

    /// Every nonblocking write is ordered against synchronous task revocation.
    /// Never hold the gate across approval or a wait for socket writability.
    pub async fn send(&mut self, mut bytes: &[u8]) -> Result<()> {
        if self.closed {
            return Err(Refusal::SecretNotDelivered);
        }
        while !bytes.is_empty() {
            if *self.stop.borrow() {
                return Err(unverified(self.shared.program));
            }
            tokio::select! {
                biased;
                _ = self.stop.changed() => return Err(unverified(self.shared.program)),
                ready = self.stream.writable() => ready.map_err(|_| Refusal::SecretNotDelivered)?,
            }
            let gate = self
                .shared
                .gate
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.check(&gate)?;
            match self.stream.try_write(bytes) {
                Ok(0) => return Err(Refusal::SecretNotDelivered),
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(Refusal::SecretNotDelivered),
            }
        }
        Ok(())
    }

    /// Deliver while an authorization read guard remains held by the caller.
    /// No Tokio reactor progress is required. A stopped reader must not hold
    /// authorization revocation hostage, so local writes have a short deadline.
    pub fn send_sync(&mut self, bytes: &[u8]) -> Result<()> {
        if self.closed {
            return Err(Refusal::SecretNotDelivered);
        }
        let result = self.send_sync_until(bytes, std::time::Instant::now() + SYNC_SEND_TIMEOUT);
        if result.is_err() {
            self.closed = true;
            close_stream(&self.stream);
        }
        result
    }

    fn send_sync_until(&self, mut bytes: &[u8], deadline: std::time::Instant) -> Result<()> {
        while !bytes.is_empty() {
            if std::time::Instant::now() >= deadline {
                return Err(Refusal::SecretNotDelivered);
            }
            let written = {
                let gate = self.shared.gate.lock().unwrap_or_else(|e| e.into_inner());
                self.check(&gate)?;
                write_sync(&self.stream, bytes, deadline)
            };
            match written {
                Ok(0) => return Err(Refusal::SecretNotDelivered),
                Ok(n) => bytes = &bytes[n..],
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::Interrupted =>
                {
                    wait_sync(&self.stream, deadline).map_err(|_| Refusal::SecretNotDelivered)?;
                }
                Err(_) => return Err(Refusal::SecretNotDelivered),
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn door_peer_connected(stream: &Stream) -> bool {
    use std::os::fd::AsRawFd;
    let mut status = libc::pollfd {
        fd: stream.as_raw_fd(),
        // macOS reports a hangup only when it's asked for.
        events: libc::POLLHUP,
        revents: 0,
    };
    // Signal bytes belong to the supervisor; hangup detection must not read them.
    // SAFETY: status describes exactly one live descriptor.
    let result = unsafe { libc::poll(&mut status, 1, 0) };
    (result >= 0 || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted)
        && status.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0
}

const SYNC_SEND_TIMEOUT: Duration = Duration::from_millis(500);
/// How often an idle listener looks whether its command still runs. This only
/// clears up after a command that ended: every connection and every delivery
/// checks the command itself. Each running command has such a listener, and some
/// run for hours.
const LEADER_LOOK: Duration = Duration::from_millis(500);

#[cfg(all(test, windows))]
mod sync_windows_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        sync::{mpsc, RwLock},
        time::Instant,
    };

    #[test]
    fn peer() {
        let Some(endpoint) = std::env::var_os("AFT_SYNC_PIPE_PEER") else {
            return;
        };
        let mut release = String::new();
        std::io::stdin().read_line(&mut release).unwrap();
        assert_eq!(release, "start\n");
        let mut pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint)
            .unwrap();
        if std::env::var_os("AFT_SYNC_PIPE_OUTSIDE_JOB").is_some() {
            let result = pipe.write_all(b"deny").and_then(|()| pipe.read(&mut [0]));
            match result {
                Ok(0) => {}
                Err(error)
                    if matches!(
                        error.raw_os_error().map(|code| code as u32),
                        Some(
                            windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE
                                | windows_sys::Win32::Foundation::ERROR_NO_DATA
                                | windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED
                        )
                    ) => {}
                other => panic!("a helper replied to a process outside its call Job: {other:?}"),
            }
            return;
        }
        pipe.write_all(b"ping").unwrap();
        if std::env::var_os("AFT_SYNC_PIPE_NO_READ").is_some() {
            std::thread::sleep(Duration::from_secs(2));
        } else {
            if std::env::var_os("AFT_SYNC_PIPE_LATE_READ").is_some() {
                // Hold the read until the test says the handler has returned.
                release.clear();
                std::io::stdin().read_line(&mut release).unwrap();
                assert_eq!(release, "read\n");
            }
            let mut response = [0; 4];
            pipe.read_exact(&mut response).unwrap();
            assert_eq!(&response, b"pong");
        }
    }

    fn exercise(nonreading: bool, late_read: bool) {
        let authorization = Arc::new(RwLock::new(true));
        let revoke = authorization.clone();
        let (start_tx, start_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let listener = Listener::bind(
            Path::new(""),
            Program::Ssh,
            Arc::new(|_, _| Ok(())),
            Arc::new(move |mut connection| {
                let authorization = authorization.clone();
                let start = start_tx.clone();
                let result = result_tx.clone();
                Box::pin(async move {
                    let mut request = [0; 4];
                    connection.read_exact(&mut request).await?;
                    assert_eq!(&request, b"ping");
                    let guard = authorization.read().unwrap();
                    start.send(()).unwrap();
                    let started = Instant::now();
                    let payload = if nonreading {
                        vec![1; 8 * 1024 * 1024]
                    } else {
                        b"pong".to_vec()
                    };
                    let sent = connection.send_sync(&payload);
                    if nonreading {
                        assert!(connection.send_sync(b"tail").is_err());
                    }
                    drop(guard);
                    result.send((sent, started.elapsed())).unwrap();
                    Ok(())
                })
            }),
        )
        .unwrap();
        let revoker = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            *revoke.write().unwrap() = false;
            done_tx.send(()).unwrap();
        });
        let job = Arc::new(super::super::windows_job::WindowsJob::new().unwrap());
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "local_secret::helper::sync_windows_tests::peer",
                "--nocapture",
            ])
            .env("AFT_SYNC_PIPE_PEER", listener.endpoint())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
        if nonreading {
            command.env("AFT_SYNC_PIPE_NO_READ", "1");
        }
        if late_read {
            command.env("AFT_SYNC_PIPE_LATE_READ", "1");
        }
        let mut child = command.spawn().unwrap();
        job.assign_and_resume(&mut child).unwrap();
        let identity = ProcessIdentity::of_spawned(&child, Program::Ssh).unwrap();
        listener
            .arm(CallSession::with_job(identity, job, Program::Ssh).unwrap())
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"start\n").unwrap();
        let (sent, elapsed) = result_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if late_read {
            // The handler returns right after reporting its result. Let the
            // listener finish with the connection before the client reads,
            // well inside the delivery deadline the listener waits for.
            std::thread::sleep(Duration::from_millis(100));
            stdin.write_all(b"read\n").unwrap();
        }
        drop(stdin);
        assert_eq!(sent.is_err(), nonreading);
        if nonreading {
            assert!(
                elapsed >= SYNC_SEND_TIMEOUT.saturating_sub(Duration::from_millis(25)),
                "write failed before exercising backpressure: {elapsed:?}"
            );
        }
        assert!(elapsed < SYNC_SEND_TIMEOUT + Duration::from_secs(1));
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        revoker.join().unwrap();
        assert!(child.wait().unwrap().success());
        listener.revoke();
    }

    #[test]
    fn sync_pipe_delivers_under_the_authorization_guard() {
        exercise(false, false);
    }
    #[test]
    fn sync_pipe_reply_survives_the_handler_returning_before_the_client_reads() {
        exercise(false, true);
    }
    #[test]
    fn sync_pipe_deadline_releases_the_guard_for_a_nonreading_peer() {
        exercise(true, false);
    }

    #[test]
    fn named_pipe_refuses_a_live_helper_outside_the_call_job() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let deliveries = calls.clone();
        let listener = Listener::bind(
            Path::new(""),
            Program::Ssh,
            Arc::new(|_, _| Ok(())),
            Arc::new(move |mut connection| {
                deliveries.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let mut request = [0; 4];
                    connection.read_exact(&mut request).await?;
                    assert_eq!(&request, b"ping");
                    connection.send(b"pong").await
                })
            }),
        )
        .unwrap();
        let endpoint = listener.endpoint().to_owned();
        let job = Arc::new(super::super::windows_job::WindowsJob::new().unwrap());
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "local_secret::helper::sync_windows_tests::peer",
                "--nocapture",
            ])
            .env("AFT_SYNC_PIPE_PEER", &endpoint)
            .stdin(Stdio::piped());
        let mut outsider = command
            .env("AFT_SYNC_PIPE_OUTSIDE_JOB", "1")
            .spawn()
            .unwrap();
        let mut leader = command
            .env_remove("AFT_SYNC_PIPE_OUTSIDE_JOB")
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
            .spawn()
            .unwrap();
        job.assign_and_resume(&mut leader).unwrap();
        let identity = ProcessIdentity::of_spawned(&leader, Program::Ssh).unwrap();
        listener
            .arm(CallSession::with_job(identity, job, Program::Ssh).unwrap())
            .unwrap();

        // The same image gets a reply only after Windows proves Job membership.
        // Keep the leader alive on stdin while the outsider makes its request.
        outsider
            .stdin
            .take()
            .unwrap()
            .write_all(b"start\n")
            .unwrap();
        let outside_status = wait_for_peer(&mut outsider);
        assert!(leader.try_wait().unwrap().is_none());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "outsider invoked the handler"
        );
        leader.stdin.take().unwrap().write_all(b"start\n").unwrap();
        let inside_status = wait_for_peer(&mut leader);
        assert!(outside_status.success(), "outside Job: {outside_status}");
        assert!(
            inside_status.success(),
            "inside Job: {inside_status}; handler calls: {}; diagnostics: {:?}",
            calls.load(Ordering::SeqCst),
            listener.shared.logs.lock().unwrap()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "verified peer must invoke the handler once"
        );

        listener.revoke();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&endpoint)
            {
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                state => assert!(
                    Instant::now() < deadline,
                    "helper pipe was not removed: {state:?}"
                ),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_peer(child: &mut std::process::Child) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("named-pipe client timed out");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)]
fn write_sync(
    stream: &Arc<Stream>,
    bytes: &[u8],
    _deadline: std::time::Instant,
) -> io::Result<usize> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "macos")]
    {
        let yes: libc::c_int = 1;
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&yes as *const libc::c_int).cast(),
                std::mem::size_of_val(&yes) as _,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;
    let n = unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), flags) };
    if n >= 0 {
        return Ok(n as usize);
    }
    Err(io::Error::last_os_error())
}

#[cfg(unix)]
fn wait_sync(stream: &Arc<Stream>, deadline: std::time::Instant) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // Never hold the transport gate while polling. Recheck identity and task
    // revocation again before every write after readiness changes.
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    let remaining = deadline
        .saturating_duration_since(std::time::Instant::now())
        .as_millis()
        .min(25) as i32;
    let ready = unsafe { libc::poll(&mut fd, 1, remaining) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return Err(io::Error::other("helper connection closed"));
    }
    Ok(())
}

#[cfg(windows)]
fn wait_sync(_stream: &Arc<Stream>, _deadline: std::time::Instant) -> io::Result<()> {
    std::thread::sleep(Duration::from_millis(1));
    Ok(())
}

#[cfg(unix)]
fn close_stream(stream: &Arc<Stream>) {
    use std::os::fd::AsRawFd;
    unsafe {
        libc::shutdown(stream.as_raw_fd(), libc::SHUT_RDWR);
    }
}

#[cfg(windows)]
fn write_sync(
    stream: &Arc<Stream>,
    bytes: &[u8],
    deadline: std::time::Instant,
) -> io::Result<usize> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::*,
        Storage::FileSystem::WriteFile,
        System::{Threading::*, IO::*},
    };
    struct Pending {
        overlapped: OVERLAPPED,
        _event: OwnedHandle,
        bytes: Vec<u8>,
    }
    // The kernel owns the OVERLAPPED pointer until completion. On cancellation,
    // one reaper thread owns the boxed storage and waits before freeing it.
    unsafe impl Send for Pending {}
    impl Pending {
        fn finish(self: Box<Self>, stream: Arc<Stream>) {
            let mut ignored = 0;
            unsafe {
                GetOverlappedResult(stream.as_raw_handle(), &self.overlapped, &mut ignored, 1);
            }
        }
    }
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    let mut pending = Box::new(Pending {
        overlapped: unsafe { std::mem::zeroed() },
        _event: event,
        bytes: bytes[..bytes.len().min(64 * 1024)].to_vec(),
    });
    // The pipe belongs to Tokio's I/O completion port (IOCP). The event's low bit
    // suppresses an IOCP packet for this independently owned OVERLAPPED, which
    // Tokio cannot decode.
    pending.overlapped.hEvent =
        ((pending._event.as_raw_handle() as usize) | 1) as *mut std::ffi::c_void;
    let mut written = 0;
    let result = unsafe {
        WriteFile(
            stream.as_raw_handle(),
            pending.bytes.as_ptr(),
            u32::try_from(pending.bytes.len())
                .map_err(|_| io::Error::other("oversized helper write"))?,
            &mut written,
            &mut pending.overlapped,
        )
    };
    if result != 0 {
        return Ok(written as usize);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
        return Err(error);
    }
    let remaining = deadline
        .saturating_duration_since(std::time::Instant::now())
        .as_millis()
        .min(u32::MAX as u128) as u32;
    if unsafe { WaitForSingleObject(pending._event.as_raw_handle(), remaining) } == WAIT_OBJECT_0 {
        if unsafe {
            GetOverlappedResult(stream.as_raw_handle(), &pending.overlapped, &mut written, 0)
        } != 0
        {
            return Ok(written as usize);
        }
        return Err(io::Error::last_os_error());
    }
    unsafe {
        CancelIoEx(stream.as_raw_handle(), &pending.overlapped);
    }
    close_stream(stream);
    let stream = stream.clone();
    std::thread::spawn(move || pending.finish(stream));
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "helper delivery deadline",
    ))
}

#[cfg(windows)]
fn close_stream(stream: &Arc<Stream>) {
    use std::os::windows::io::AsRawHandle;
    unsafe {
        windows_sys::Win32::System::Pipes::DisconnectNamedPipe(stream.as_raw_handle());
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn local_secret_temp_root_rejects_symlink_and_non_private_directory() {
        let parent = tempfile::tempdir_in(socket_parent()).unwrap();
        let uid = unsafe { libc::geteuid() };
        let root = parent.path().join("private");
        ensure_private_root(&root, uid).unwrap();
        ensure_private_root(&root, uid).unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert_eq!(
            ensure_private_root(&link, uid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            ensure_private_root(&root, uid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn local_secret_helper_cleanup_requires_private_records_and_a_dead_owner() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let create = |suffix: u32| {
            let path = root.path().join(format!("aft-secret-{suffix:032x}"));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let live = create(1);
        super::write_owner(&live).unwrap();
        let malformed = create(2);
        crate::private_storage::write(malformed.join("owner.json"), b"not an owner").unwrap();
        let no_record = create(3);
        let reused = create(4);
        super::write_owner(&reused).unwrap();
        let mut record: super::Owner =
            serde_json::from_slice(&std::fs::read(reused.join("owner.json")).unwrap()).unwrap();
        record.start_time += 1;
        crate::private_storage::write(
            reused.join("owner.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let socket = std::os::unix::net::UnixListener::bind(reused.join("agent.sock")).unwrap();
        let permissive = create(5);
        crate::private_storage::write(
            permissive.join("owner.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&permissive, std::fs::Permissions::from_mode(0o755)).unwrap();
        let symlinked = root.path().join(format!("aft-secret-{:032x}", 6));
        std::os::unix::fs::symlink(&reused, &symlinked).unwrap();
        let report = super::cleanup_dead_in(root.path());
        assert_eq!(report.directories_removed, 1);
        assert!(!report.stopped_early);
        assert!(
            !reused.exists(),
            "a reused PID cannot keep a dead owner's socket"
        );
        assert!(live.exists());
        assert!(malformed.exists());
        assert!(no_record.exists());
        assert!(permissive.exists());
        assert!(std::fs::symlink_metadata(symlinked).is_ok());
        drop(socket);
    }

    #[test]
    fn local_secret_helper_cleanup_stops_at_the_entry_cap_and_reports_it() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..10_001 {
            std::fs::write(root.path().join(format!("unrelated-{index}")), b"").unwrap();
        }
        let logs = Arc::new(Mutex::new(Vec::new()));
        let report = crate::logging::capture_log_lines_into(logs.clone(), || {
            super::cleanup_dead_in(root.path())
        });
        assert!(report.entries_examined > 0);
        assert!(report.entries_examined <= 10_000);
        assert_eq!(report.directories_removed, 0);
        assert!(report.stopped_early);
        let logs = logs.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].ends_with(&format!(
            "local secret socket cleanup: entries_examined={} directories_removed=0 stopped_early=true",
            report.entries_examined
        )));
    }

    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PEER: &str = "local_secret::helper::tests::helper_peer";

    fn sync_connection() -> (
        Connection,
        Running,
        UnixStream,
        tokio::runtime::Runtime,
        tempfile::TempDir,
    ) {
        let root = crate::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&root).unwrap();
        let directory = tempfile::tempdir_in(root).unwrap();
        let mut command = Command::new("/bin/sleep");
        command.arg("10");
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let peer = Running(command.spawn().unwrap());
        let session = session(&peer.0);
        let caller = session.verify_session(peer.0.id(), Program::Ssh).unwrap();
        let (stream, reader) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let entered = runtime.enter();
        let stream = Arc::new(Stream::from_std(stream).unwrap());
        drop(entered);
        let (stop, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            gate: Mutex::new(Gate {
                active: true,
                session: Some(session),
            }),
            stop,
            program: Program::Ssh,
            check: Arc::new(|_, _| Ok(())),
            directory: directory.path().to_path_buf(),
            preserve_endpoint: std::sync::atomic::AtomicBool::new(false),
            armed: watch::channel(true).0,
            logs: Arc::new(Mutex::new(Vec::new())),
        });
        let connection = Connection {
            stream,
            caller,
            #[cfg(target_os = "linux")]
            process: None,
            stop: shared.stop.subscribe(),
            shared,
            closed: false,
        };
        (connection, peer, reader, runtime, directory)
    }

    #[test]
    fn sync_send_delivers_and_rechecks_revocation_before_more_bytes() {
        let (mut connection, _peer, mut reader, _runtime, _directory) = sync_connection();
        connection.send_sync(b"pong").unwrap();
        let mut bytes = [0; 4];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"pong");
        connection.shared.revoke();
        assert!(connection.send_sync(b"must not arrive").is_err());
        assert!(connection.send_sync(b"nor this").is_err());
        assert_eq!(reader.read(&mut bytes).unwrap(), 0);
    }

    #[test]
    fn sync_send_deadline_releases_authorization_guard_for_a_nonreading_peer() {
        use std::{
            os::fd::AsRawFd,
            sync::{mpsc, RwLock},
            time::Instant,
        };
        let (mut connection, _peer, mut reader, _runtime, _directory) = sync_connection();
        let size: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    connection.stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const libc::c_int).cast(),
                    std::mem::size_of_val(&size) as _,
                )
            },
            0
        );
        let authorization = Arc::new(RwLock::new(true));
        let revoke = authorization.clone();
        let (start_tx, start_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            *revoke.write().unwrap() = false;
            done_tx.send(()).unwrap();
        });
        let guard = authorization.read().unwrap();
        start_tx.send(()).unwrap();
        let payload = vec![1; 8 * 1024 * 1024];
        let started = Instant::now();
        assert_eq!(
            connection.send_sync(&payload),
            Err(Refusal::SecretNotDelivered)
        );
        assert!(started.elapsed() >= SYNC_SEND_TIMEOUT.saturating_sub(Duration::from_millis(25)));
        assert!(started.elapsed() < SYNC_SEND_TIMEOUT + Duration::from_secs(1));
        assert!(
            done_rx.try_recv().is_err(),
            "authorization guard escaped the send"
        );
        assert!(connection.send_sync(b"tail").is_err());
        drop(guard);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert!(!received.is_empty() && received.len() < payload.len());
        assert!(received.iter().all(|byte| *byte == 1));
    }

    #[test]
    fn helper_peer() {
        let Some(path) = std::env::var_os("AFT_HELPER_TEST_PEER") else {
            return;
        };
        let mut stream = UnixStream::connect(path).unwrap();
        // macOS refuses to set a time limit once the other side has closed the
        // connection, which a denied one can be already.
        let limited = stream.set_read_timeout(Some(Duration::from_secs(5)));
        if let Err(error) = limited.and_then(|()| stream.write_all(b"ping")) {
            assert!(
                std::env::var_os("AFT_HELPER_TEST_DENIED").is_some(),
                "{error}"
            );
            return;
        }
        let mut response = [0; 4];
        let result = stream.read_exact(&mut response);
        if std::env::var_os("AFT_HELPER_TEST_DENIED").is_some() {
            assert!(result.is_err());
        } else {
            result.unwrap();
            assert_eq!(&response, b"pong");
        }
    }

    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_peer(listener: &Listener, own_session: bool, denied: bool) -> Running {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read start; exec \"$0\" --exact \"$1\" --nocapture"])
            .arg(std::env::current_exe().unwrap())
            .arg(PEER)
            .env("AFT_HELPER_TEST_PEER", listener.endpoint())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if denied {
            command.env("AFT_HELPER_TEST_DENIED", "1");
        }
        if own_session {
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        Running(command.spawn().unwrap())
    }

    fn session(child: &Child) -> CallSession {
        // pre_exec has completed before spawn returns.
        CallSession::new(
            ProcessIdentity::of_spawned(child, Program::Ssh).unwrap(),
            unsafe { libc::geteuid() },
            Program::Ssh,
        )
        .unwrap()
    }

    fn release(child: &mut Running) {
        child.0.stdin.take().unwrap().write_all(b"start\n").unwrap();
    }

    fn listener(parent: &Path, calls: Arc<AtomicUsize>, check: CallerCheck) -> Listener {
        Listener::bind(
            parent,
            Program::Ssh,
            check,
            Arc::new(move |mut connection| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let mut request = [0; 4];
                    connection.read_exact(&mut request).await?;
                    assert_eq!(&request, b"ping");
                    connection.send(b"pong").await
                })
            }),
        )
        .unwrap()
    }

    #[test]
    fn helper_accepts_call_child_and_never_invokes_handler_for_outsider() {
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let listener = listener(root.path(), calls.clone(), Arc::new(|_, _| Ok(())));
        assert_eq!(
            std::fs::metadata(listener.endpoint().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(listener.endpoint())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let mut inside = spawn_peer(&listener, true, false);
        listener.arm(session(&inside.0)).unwrap();
        let mut outside = spawn_peer(&listener, false, true);
        release(&mut outside);
        assert!(outside.0.wait().unwrap().success());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        release(&mut inside);
        assert!(inside.0.wait().unwrap().success());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn helper_program_check_runs_before_handler_and_again_before_delivery() {
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let checks = Arc::new(AtomicUsize::new(0));
        let observed = checks.clone();
        let listener = listener(
            root.path(),
            calls.clone(),
            Arc::new(move |_, _| {
                if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(())
                } else {
                    Err(unverified(Program::Ssh))
                }
            }),
        );
        let mut peer = spawn_peer(&listener, true, true);
        listener.arm(session(&peer.0)).unwrap();
        release(&mut peer);
        assert!(peer.0.wait().unwrap().success());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(checks.load(Ordering::SeqCst), 2);

        let refused = listener_for_refused_check(root.path(), calls.clone());
        let mut peer = spawn_peer(&refused, true, true);
        refused.arm(session(&peer.0)).unwrap();
        release(&mut peer);
        assert!(peer.0.wait().unwrap().success());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn listener_for_refused_check(parent: &Path, calls: Arc<AtomicUsize>) -> Listener {
        listener(
            parent,
            calls,
            Arc::new(|_, _| Err(unverified(Program::Ssh))),
        )
    }

    #[test]
    fn helper_unarmed_and_revoked_connections_deliver_nothing() {
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let listener = listener(root.path(), calls.clone(), Arc::new(|_, _| Ok(())));
        let mut peer = spawn_peer(&listener, true, true);
        let session = session(&peer.0);
        release(&mut peer);
        assert!(peer.0.wait().unwrap().success());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        listener.revoke();
        assert!(!listener.endpoint().exists());
        assert!(UnixStream::connect(listener.endpoint()).is_err());
        assert!(listener.arm(session).is_err());
    }

    #[test]
    fn helper_leader_exit_removes_socket_without_a_connection() {
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let listener = listener(
            root.path(),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(|_, _| Ok(())),
        );
        let mut peer = spawn_peer(&listener, true, false);
        listener.arm(session(&peer.0)).unwrap();
        peer.0.kill().unwrap();
        peer.0.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while listener.endpoint().exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn helper_setup_does_not_probe_ssh_or_change_plain_ls() {
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let listener = listener(
            root.path(),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(|_, _| Ok(())),
        );
        std::fs::write(root.path().join("visible"), b"x").unwrap();
        for candidate in [
            None,
            Some("#!/bin/sh\nexit 77\n"),
            Some("#!/bin/sh\nprintf OpenSSH_8.8\n"),
        ] {
            let bin = root.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            if let Some(body) = candidate {
                std::fs::write(bin.join("ssh"), body).unwrap();
            }
            let mut env = HashMap::from([("PATH".into(), bin.to_string_lossy().into_owned())]);
            listener.inject_agent_environment(&mut env);
            assert!(!env.contains_key("SSH_ASKPASS"));
            assert!(!env.contains_key("GIT_ASKPASS"));
            assert!(!env.contains_key("SUDO_ASKPASS"));
            let run = |helpers: bool| {
                let mut command = Command::new("/bin/ls");
                command.arg(root.path()).env("PATH", &env["PATH"]);
                if helpers {
                    command.envs(&env);
                }
                command.output().unwrap()
            };
            let before = run(false);
            let after = run(true);
            assert!(after.status.success());
            assert_eq!(after.stdout, before.stdout);
            assert_eq!(after.stderr, before.stderr);
        }
    }

    #[test]
    fn helper_logs_only_program_and_refusal_code() {
        // Carry invented sensitive bytes through real transport I/O, then cause
        // a logged handler refusal. Neither I/O nor diagnostics may print them.
        let payload = b"value-marker typed-text-marker sealed-bytes-marker private-key-marker";
        let root = tempfile::tempdir_in(super::socket_parent()).unwrap();
        let listener = Listener::bind(
            root.path(),
            Program::Sudo,
            Arc::new(|_, _| Ok(())),
            Arc::new(move |mut connection| {
                Box::pin(async move {
                    let mut request = zeroize::Zeroizing::new(vec![0; payload.len()]);
                    connection.read_exact(&mut request).await?;
                    assert_eq!(&request[..], payload);
                    Err(Refusal::SecretNotDelivered)
                })
            }),
        )
        .unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read start; exec \"$0\" --exact \"$1\" --nocapture"])
            .arg(std::env::current_exe().unwrap())
            .arg("local_secret::helper::tests::helper_log_peer")
            .env("AFT_HELPER_LOG_ENDPOINT", listener.endpoint())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut peer = Running(command.spawn().unwrap());
        listener.arm(session(&peer.0)).unwrap();
        release(&mut peer);
        assert!(peer.0.wait().unwrap().success());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let lines = loop {
            let lines = listener.shared.logs.lock().unwrap().clone();
            if !lines.is_empty() {
                break lines;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "handler refusal was not logged"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("program=sudo code=secret_not_delivered"));
        for value in std::str::from_utf8(payload).unwrap().split_whitespace() {
            assert!(!lines[0].contains(value));
        }
    }

    #[test]
    fn helper_log_peer() {
        let Some(endpoint) = std::env::var_os("AFT_HELPER_LOG_ENDPOINT") else {
            return;
        };
        let mut stream = UnixStream::connect(endpoint).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"value-marker typed-text-marker sealed-bytes-marker private-key-marker")
            .unwrap();
        let mut output = [0; 1];
        assert_eq!(stream.read(&mut output).unwrap(), 0);
    }
}
