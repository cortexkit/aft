//! Per-connection OpenSSH agent protocol. Backends see only validated login
//! requests; neither a private key nor a passphrase crosses this interface.
//!
//! A signature needs the person's approval for that login, a server that is in the
//! person's known hosts and has proven its key, and a request for exactly the user of
//! that login. These rules hold for whoever sends the request.
//!
//! The check that the connecting process is ssh keeps other programs from asking by
//! mistake or without effort. It can't guarantee which program of an approved command
//! uses the connection: a process can hand it to another one and then become ssh, and
//! ssh runs code of the command (`LD_PRELOAD`, `ProxyCommand`).
//!
//! Local signature verification supports Ed25519, RSA SHA-256/SHA-512 with keys
//! of at least 2048 bits, and ECDSA P-256/P-384. Other key/signature algorithms
//! use `ssh_key_type_unsupported`; unverified host
//! certificates use `ssh_host_unknown`.

use super::caller::{CallSession, VerifiedCaller};
use super::helper::{Connection, Handler};
use super::known_hosts::{self, put_string, verify_signature, KnownHosts, Reader};
use super::refusal::{NothingGiven, Program, Refusal};
use super::statement::SshTarget;
use super::trusted_binary::{self, FileIdentity, TrustedBinary};
use crate::sandbox_spawn::SpawnPlan;
use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, Refusal<'static>>;
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
pub type Delivery<'a> = dyn FnMut(&[u8]) -> Result<()> + Send + 'a;

#[derive(Clone, Debug)]
pub struct Identity {
    pub public_key: Vec<u8>,
    pub comment: String,
}

/// Metadata comes from the connecting process and the verified ssh's `-G`, not
/// from the shell command or an agent protocol message.
#[derive(Clone, Debug)]
pub struct Login {
    pub target: SshTarget,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub identity_files: Vec<PathBuf>,
}

pub trait Backend: Send + Sync {
    /// Listing identities must not create or consume an approval.
    fn identities<'a>(&'a self, login: &'a Login) -> BackendFuture<'a, Vec<Identity>>;
    /// Invoke `deliver` exactly once from inside the broker's `Approved::deliver`
    /// closure. Its authorization read guard must cover the entire synchronous
    /// callback: signature verification, caller recheck, and socket delivery.
    /// Never release that guard and return signature bytes for a later send.
    fn sign<'a>(
        &'a self,
        login: &'a Login,
        key: &'a [u8],
        data: &'a [u8],
        flags: u32,
        deliver: &'a mut Delivery<'_>,
    ) -> BackendFuture<'a, ()>;
    /// The backend records this in the call's refusal stream (including saved
    /// background output). Host names borrow from the resolved login.
    fn refused(&self, refusal: Refusal<'_>);
}

pub struct CallPolicy {
    pub session: CallSession,
    pub ssh: Option<TrustedBinary>,
    pub plan: SpawnPlan,
    pub environment: HashMap<String, String>,
    pub home: PathBuf,
    /// Read before the call's command started, never during a login.
    pub known_hosts: Arc<KnownHosts>,
    /// The `ssh` that AFT put on the call's `PATH`, if there is one.
    #[cfg(unix)]
    pub starter: Option<Arc<super::ssh_starter::Starter>>,
    pub invoking_uid: u32,
    /// Where a sandboxed probe keeps its scratch and supervision files.
    #[cfg(windows)]
    pub paths: crate::bash_background::persistence::TaskPaths,
}

/// Share one cache across calls. Failed/unknown banners are cached too, so an
/// unrecognized executable cannot repeatedly cause version probes.
#[derive(Default)]
pub struct VersionCache(Mutex<Vec<(FileIdentity, bool)>>);
impl VersionCache {
    fn check(&self, identity: FileIdentity, probe: impl FnOnce() -> Result<Vec<u8>>) -> Result<()> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let accepted = if let Some((_, accepted)) = entries.iter().find(|(id, _)| *id == identity) {
            *accepted
        } else {
            let accepted = probe().is_ok_and(|banner| supported_version(&banner));
            entries.push((identity, accepted));
            accepted
        };
        if accepted {
            Ok(())
        } else {
            Err(Refusal::SshTooOld)
        }
    }
}

pub struct Agent {
    policy: CallPolicy,
    backend: Arc<dyn Backend>,
    versions: Arc<VersionCache>,
    #[cfg(all(unix, any(test, feature = "test-support")))]
    test_login: Option<Login>,
}

impl Agent {
    pub fn new(
        policy: CallPolicy,
        backend: Arc<dyn Backend>,
        versions: Arc<VersionCache>,
    ) -> Arc<Self> {
        Arc::new(Self {
            policy,
            backend,
            versions,
            #[cfg(all(unix, any(test, feature = "test-support")))]
            test_login: None,
        })
    }

    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub(crate) fn with_test_login(self: Arc<Self>, login: Login) -> Arc<Self> {
        let mut agent = Arc::try_unwrap(self).ok().unwrap();
        agent.test_login = Some(login);
        Arc::new(agent)
    }

    /// The listener's CallerCheck must perform session checks only, not image
    /// checks: ssh-add's prohibited operations need the operation refusal.
    pub fn handler(self: &Arc<Self>) -> Handler {
        let agent = self.clone();
        Arc::new(move |mut connection| {
            let agent = agent.clone();
            Box::pin(async move {
                if let Err(refusal) = agent.serve(&mut connection).await {
                    agent.backend.refused(refusal);
                }
                Ok(()) // Dropping the connection closes it after every refusal.
            })
        })
    }

    async fn serve(&self, connection: &mut Connection) -> Result<()> {
        let mut state = State::default();
        let mut login = None;
        loop {
            let mut length = [0; 4];
            match connection.read_exact(&mut length).await {
                Err(Refusal::SecretNotDelivered) => return Ok(()), // Client closed between requests.
                result => result?,
            }
            let length = u32::from_be_bytes(length) as usize;
            if length == 0 || length > MAX_PACKET {
                return Err(unverified());
            }
            let mut packet = vec![0; length];
            connection.read_exact(&mut packet).await?;
            // Recheck the peer's call-session (or Job) membership and the root
            // shell's pid/start time before even decoding the agent operation.
            let admitted = admit_request(
                &packet,
                || {
                    connection
                        .caller()
                        .recheck(&self.policy.session, Program::Ssh)
                },
                || self.verified_ssh(connection.caller()),
            );
            let (operation, ssh) = match admitted {
                // Another program of the call, such as `ssh-add -l`, only looked
                // for keys. It gets none, but no secret was asked for either.
                Err(Refusal::SecretProgramNotServed { .. })
                    if matches!(classify(&packet), Ok(Operation::List)) =>
                {
                    crate::slog_debug!("ssh agent: another program asked for the list of keys");
                    return Ok(());
                }
                admitted => admitted?,
            };
            if login.is_none() {
                let caller = connection.caller().clone();
                login = Some(self.resolve(&caller, &ssh).await?);
            }
            let login = login.as_ref().unwrap();
            let response = match operation {
                Operation::List => {
                    state.identities = self.backend.identities(login).await?;
                    let mut response = vec![12]; // SSH2_AGENT_IDENTITIES_ANSWER
                    response.extend_from_slice(&(state.identities.len() as u32).to_be_bytes());
                    for identity in &state.identities {
                        put_string(&mut response, &identity.public_key);
                        put_string(&mut response, identity.comment.as_bytes());
                    }
                    response
                }
                Operation::Bind {
                    host_key,
                    session,
                    signature,
                    forwarding,
                } => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_err(|_| unverified())?
                        .as_secs();
                    let trusted = self.policy.known_hosts.trusts(
                        &login.target.host,
                        login.target.port,
                        host_key,
                        now,
                    );
                    match state.bind(host_key, session, signature, forwarding, trusted) {
                        Err(BindError::Host) => {
                            self.backend.refused(Refusal::SshHostUnknown {
                                host: Some(&login.target.host),
                            });
                            return Ok(());
                        }
                        Err(BindError::Refusal(refusal)) => return Err(refusal),
                        Err(BindError::Unsupported(algorithm)) => {
                            self.backend.refused(Refusal::SshKeyTypeUnsupported {
                                algorithm: &algorithm,
                            });
                            return Ok(());
                        }
                        Ok(()) => vec![6], // SSH_AGENT_SUCCESS
                    }
                }
                Operation::Sign { key, data, flags } => {
                    let mut deliver = |signature: &[u8]| {
                        connection
                            .caller()
                            .recheck(&self.policy.session, Program::Ssh)?;
                        connection.caller().verify_image(&ssh, Program::Ssh)?;
                        let mut response = vec![14]; // SSH2_AGENT_SIGN_RESPONSE
                        put_string(&mut response, signature);
                        let mut framed = Vec::new();
                        put_string(&mut framed, &response);
                        connection.send_sync(&framed)
                    };
                    match state
                        .sign(self.backend.as_ref(), login, key, data, flags, &mut deliver)
                        .await
                    {
                        Ok(()) => {}
                        Err(SignError::Refusal(refusal)) => return Err(refusal),
                        Err(SignError::Unsupported(algorithm)) => {
                            self.backend.refused(Refusal::SshKeyTypeUnsupported {
                                algorithm: &algorithm,
                            });
                            return Ok(());
                        }
                    }
                    continue;
                }
            };
            connection
                .caller()
                .recheck(&self.policy.session, Program::Ssh)?;
            connection.caller().verify_image(&ssh, Program::Ssh)?;
            let mut framed = Vec::new();
            put_string(&mut framed, &response);
            connection.send(&framed).await?;
        }
    }

    fn verified_ssh(&self, caller: &VerifiedCaller) -> Result<TrustedBinary> {
        let ssh = self.policy.ssh.as_ref().ok_or_else(unverified)?;
        let current = trusted_binary::verify_path_for_plan(
            ssh.path(),
            self.policy.invoking_uid,
            &self.policy.plan,
            Program::Ssh,
        )?;
        if current.identity() != ssh.identity() {
            return Err(unverified());
        }
        other_program(caller.verify_image(ssh, Program::Ssh), || {
            caller.recheck(&self.policy.session, Program::Ssh)
        })?;
        Ok(current)
    }

    async fn resolve(&self, caller: &VerifiedCaller, ssh: &TrustedBinary) -> Result<Login> {
        #[cfg(all(unix, any(test, feature = "test-support")))]
        if let Some(login) = &self.test_login {
            return Ok(login.clone());
        }
        caller.recheck(&self.policy.session, Program::Ssh)?;
        let (argv, cwd) = process_arguments(caller.identity().pid).ok_or_else(unverified)?;
        #[cfg(unix)]
        if let Some(starter) = &self.policy.starter {
            starter.reached_agent(caller.identity(), &argv);
        }
        caller.recheck(&self.policy.session, Program::Ssh)?;
        caller.verify_image(ssh, Program::Ssh)?;
        let mut environment = self.policy.environment.clone();
        // Start clean, then keep the call's ordinary environment, never a helper
        // endpoint or managed git proxy/config route. Match exec inherits this.
        environment.retain(|name, _| !helper_variable(name));
        let version = self.probe(ssh, &["-V".into()], &cwd, &environment, true)?;
        let versions = self.versions.clone();
        let identity = ssh.identity();
        tokio::task::spawn_blocking(move || versions.check(identity, version))
            .await
            .map_err(|_| unverified())??;
        #[cfg(unix)]
        let configured = match &self.policy.starter {
            Some(starter) => starter.with_key_files(argv.clone()),
            None => argv.clone(),
        };
        #[cfg(windows)]
        let configured = argv.clone();
        let configuration = std::iter::once("-G".to_owned())
            .chain(configured.into_iter().skip(1))
            .collect::<Vec<_>>();
        let output = self.probe(ssh, &configuration, &cwd, &environment, false)?;
        let output = tokio::task::spawn_blocking(output)
            .await
            .map_err(|_| unverified())??;
        caller.recheck(&self.policy.session, Program::Ssh)?;
        caller.verify_image(ssh, Program::Ssh)?;
        #[cfg(unix)]
        let argv = match &self.policy.starter {
            Some(starter) => starter.typed_command(argv),
            None => argv,
        };
        parse_config(&output, argv, cwd, &self.policy.home)
    }

    /// Prepare one run of the verified ssh under the call's own sandbox rules. The
    /// result blocks, and yields the program's stdout or stderr.
    fn probe(
        &self,
        ssh: &TrustedBinary,
        args: &[String],
        cwd: &Path,
        environment: &HashMap<String, String>,
        stderr: bool,
    ) -> Result<Box<dyn FnOnce() -> Result<Vec<u8>> + Send>> {
        #[cfg(windows)]
        if matches!(self.policy.plan, SpawnPlan::Launcher { .. }) {
            let (plan, paths) = (self.policy.plan.clone(), self.policy.paths.clone());
            let (ssh, args) = (ssh.path().to_owned(), args.to_vec());
            let (cwd, environment) = (cwd.to_owned(), environment.clone());
            return Ok(Box::new(move || {
                let output = crate::sandbox_spawn::windows_mxc::provider::probe(
                    &plan,
                    &paths,
                    &ssh,
                    &args,
                    &cwd,
                    &environment,
                    helper_variable,
                    std::time::Instant::now() + SANDBOXED_PROBE_TIMEOUT,
                    MAX_PACKET,
                )
                .map_err(|error| {
                    crate::slog_debug!("sandboxed ssh probe failed: {error}");
                    unverified()
                })?;
                if !output.status.success() || output.truncated {
                    return Err(unverified());
                }
                Ok(if stderr { output.stderr } else { output.stdout }.into_bytes())
            }));
        }
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let command = probe_command(&self.policy.plan, ssh.path(), &args, cwd, environment)?;
        Ok(Box::new(move || run_probe(command, stderr)))
    }
}

/// Creating a container adds seconds to a probe that itself takes milliseconds.
#[cfg(windows)]
const SANDBOXED_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

const MAX_PACKET: usize = 1024 * 1024;

/// Explain why the connecting process isn't the verified ssh. If it still belongs
/// to the command's process session (its Job on Windows), it is another program
/// that the command started. Otherwise the session check gives the refusal.
fn other_program(image: Result<()>, session: impl FnOnce() -> Result<()>) -> Result<()> {
    image.or_else(|_| {
        session()?;
        Err(Refusal::SecretProgramNotServed {
            program: Program::Ssh,
        })
    })
}

fn unverified() -> Refusal<'static> {
    Refusal::SecretCallerUnverified {
        program: Program::Ssh,
    }
}

fn helper_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    matches!(
        name.as_str(),
        "SSH_AUTH_SOCK"
            | "SSH_ASKPASS"
            | "SSH_ASKPASS_REQUIRE"
            | "SUDO_ASKPASS"
            | "GIT_ASKPASS"
            | "GIT_CONFIG_PARAMETERS"
            | "GIT_CONFIG"
    ) || name.starts_with("GIT_CONFIG_")
}

fn supported_version(banner: &[u8]) -> bool {
    let Ok(banner) = std::str::from_utf8(banner) else {
        return false;
    };
    let Some(rest) = banner
        .strip_prefix("OpenSSH_for_Windows_")
        .or_else(|| banner.strip_prefix("OpenSSH_"))
    else {
        return false;
    };
    let Some((major, rest)) = rest.split_once('.') else {
        return false;
    };
    let minor_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (minor, mut suffix) = rest.split_at(minor_len);
    if let Some(patch) = suffix.strip_prefix('p') {
        let patch_len = patch.bytes().take_while(u8::is_ascii_digit).count();
        if patch_len == 0 {
            return false;
        }
        suffix = &patch[patch_len..];
    }
    if !major.bytes().all(|c| c.is_ascii_digit())
        || !(suffix.is_empty()
            || suffix.starts_with(',')
            || suffix.starts_with(char::is_whitespace))
    {
        return false;
    }
    matches!((major.parse::<u32>(), minor.parse::<u32>()), (Ok(major), Ok(minor)) if (major, minor) >= (8, 9))
}

fn parse_config(output: &[u8], argv: Vec<String>, cwd: PathBuf, home: &Path) -> Result<Login> {
    let text = std::str::from_utf8(output).map_err(|_| unverified())?;
    let (mut user, mut host, mut port) = (None, None, None);
    let mut identity_files = Vec::new();
    for line in text.lines() {
        let Some((name, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match name {
            "user" if user.is_none() => user = Some(value.to_owned()),
            "hostname" if host.is_none() => host = Some(value.to_owned()),
            "port" if port.is_none() => port = value.parse::<u16>().ok().filter(|p| *p > 0),
            "identityfile" if value != "none" => {
                let path = if let Some(relative) = value.strip_prefix("~/") {
                    home.join(relative)
                } else {
                    cwd.join(value)
                };
                identity_files.push(path);
            }
            _ => {}
        }
    }
    let target = SshTarget {
        user: user.filter(|u| !u.is_empty()).ok_or_else(unverified)?,
        host: host.filter(|h| !h.is_empty()).ok_or_else(unverified)?,
        port: port.ok_or_else(unverified)?,
    };
    Ok(Login {
        target,
        argv,
        cwd,
        identity_files,
    })
}

enum Operation<'a> {
    List,
    Bind {
        host_key: &'a [u8],
        session: &'a [u8],
        signature: &'a [u8],
        forwarding: bool,
    },
    Sign {
        key: &'a [u8],
        data: &'a [u8],
        flags: u32,
    },
}

fn classify(packet: &[u8]) -> Result<Operation<'_>> {
    let mut r = Reader::new(packet);
    let operation = match r.byte() {
        Some(11) => Operation::List,
        Some(13) => Operation::Sign {
            key: r.string().ok_or_else(unverified)?,
            data: r.string().ok_or_else(unverified)?,
            flags: r.u32().ok_or_else(unverified)?,
        },
        Some(27) => {
            if r.string() != Some(b"session-bind@openssh.com") {
                return Err(Refusal::SshAgentRequestRefused);
            }
            Operation::Bind {
                host_key: r.string().ok_or_else(unverified)?,
                session: r.string().ok_or_else(unverified)?,
                signature: r.string().ok_or_else(unverified)?,
                forwarding: match r.byte() {
                    Some(0) => false,
                    Some(1) => true,
                    _ => return Err(unverified()),
                },
            }
        }
        _ => return Err(Refusal::SshAgentRequestRefused),
    };
    if !r.done() {
        return Err(unverified());
    }
    Ok(operation)
}

fn admit_request<'a, T>(
    packet: &'a [u8],
    session: impl FnOnce() -> Result<()>,
    ssh: impl FnOnce() -> Result<T>,
) -> Result<(Operation<'a>, T)> {
    session()?;
    let operation = classify(packet)?;
    Ok((operation, ssh()?))
}

#[derive(Default)]
struct State {
    session: Option<Vec<u8>>,
    host_key: Option<Vec<u8>>,
    identities: Vec<Identity>,
    ended: bool,
}
enum BindError {
    Host,
    Unsupported(String),
    Refusal(Refusal<'static>),
}
#[derive(Debug, PartialEq, Eq)]
enum SignError {
    Unsupported(String),
    Refusal(Refusal<'static>),
}
impl From<Refusal<'static>> for SignError {
    fn from(refusal: Refusal<'static>) -> Self {
        Self::Refusal(refusal)
    }
}
impl State {
    async fn sign(
        &self,
        backend: &dyn Backend,
        login: &Login,
        key: &[u8],
        data: &[u8],
        flags: u32,
        deliver: &mut Delivery<'_>,
    ) -> std::result::Result<(), SignError> {
        self.validate_sign(&login.target, key, data, flags)?;
        if let Some(algorithm) = known_hosts::unsupported_key(key) {
            return Err(SignError::Unsupported(algorithm));
        }
        let mut delivered = false;
        let mut failure = None;
        let mut checked_delivery = |signature: &[u8]| {
            if delivered || failure.is_some() {
                return Err(Refusal::SecretNotDelivered);
            }
            if let Some(algorithm) = known_hosts::unsupported_signature(key, signature) {
                failure = Some(SignError::Unsupported(algorithm));
                return Err(Refusal::SecretNotDelivered);
            }
            if !verify_signature(key, data, signature) {
                let refusal = Refusal::nothing(Program::Ssh, NothingGiven::SignatureInvalid);
                failure = Some(SignError::Refusal(refusal));
                return Err(refusal);
            }
            if let Err(refusal) = deliver(signature) {
                // The connection doesn't know that it carried an approved signature.
                let refusal = match refusal {
                    Refusal::SecretNotDelivered => {
                        Refusal::nothing(Program::Ssh, NothingGiven::HandoffFailed)
                    }
                    refusal => refusal,
                };
                failure = Some(SignError::Refusal(refusal));
                return Err(refusal);
            }
            delivered = true;
            Ok(())
        };
        let result = backend
            .sign(login, key, data, flags, &mut checked_delivery)
            .await;
        drop(checked_delivery);
        if let Some(failure) = failure {
            return Err(failure);
        }
        result?;
        if !delivered {
            let refusal = Refusal::nothing(Program::Ssh, NothingGiven::HandoffFailed);
            return Err(SignError::Refusal(refusal));
        }
        Ok(())
    }

    #[cfg(test)]
    async fn test_sign(
        &self,
        backend: &dyn Backend,
        login: &Login,
        key: &[u8],
        data: &[u8],
        flags: u32,
    ) -> std::result::Result<Vec<u8>, SignError> {
        let mut output = Vec::new();
        self.sign(backend, login, key, data, flags, &mut |signature| {
            output.extend_from_slice(signature);
            Ok(())
        })
        .await?;
        Ok(output)
    }
    fn bind(
        &mut self,
        key: &[u8],
        session: &[u8],
        signature: &[u8],
        forwarding: bool,
        trusted: bool,
    ) -> std::result::Result<(), BindError> {
        let result = if self.ended || self.session.is_some() {
            Err(BindError::Refusal(unverified()))
        } else if forwarding {
            Err(BindError::Refusal(Refusal::SshForwardedRefused))
        } else if !trusted {
            Err(BindError::Host)
        } else if let Some(algorithm) = known_hosts::unsupported_signature(key, signature) {
            Err(BindError::Unsupported(algorithm))
        } else if session.is_empty() || !verify_signature(key, session, signature) {
            Err(BindError::Refusal(unverified()))
        } else {
            self.session = Some(session.to_vec());
            self.host_key = Some(key.to_vec());
            Ok(())
        };
        if result.is_err() {
            self.ended = true;
        }
        result
    }
    fn validate_sign(&self, target: &SshTarget, key: &[u8], data: &[u8], flags: u32) -> Result<()> {
        if self.ended || !self.identities.iter().any(|i| i.public_key == key) || flags & !6 != 0 {
            return Err(unverified());
        }
        let session = self.session.as_deref().ok_or_else(unverified)?;
        let mut r = Reader::new(data);
        let mut k = Reader::new(key);
        let key_algorithm = k.string().ok_or_else(unverified)?;
        if r.string() != Some(session)
            || r.byte() != Some(50)
            || r.string() != Some(target.user.as_bytes())
            || r.string() != Some(b"ssh-connection")
        {
            return Err(unverified());
        }
        let hostbound = match r.string() {
            Some(b"publickey") => false,
            Some(b"publickey-hostbound-v00@openssh.com") => true,
            _ => return Err(unverified()),
        };
        if r.byte() != Some(1) {
            return Err(unverified());
        }
        let algorithm = r.string().ok_or_else(unverified)?;
        let rsa = key_algorithm == b"ssh-rsa"
            && matches!(algorithm, b"rsa-sha2-256" | b"rsa-sha2-512" | b"ssh-rsa");
        if (!rsa && algorithm != key_algorithm) || r.string() != Some(key) {
            return Err(unverified());
        }
        // OpenSSH 8.9+ can send hostbound public-key authentication to modern
        // servers. Its appended host key must equal the verified session-bind
        // key, or a client could obtain a signature for a different server.
        if hostbound && (self.host_key.is_none() || r.string() != self.host_key.as_deref()) {
            return Err(unverified());
        }
        if !r.done() {
            return Err(unverified());
        }
        if rsa
            && ((flags == 2 && algorithm != b"rsa-sha2-256")
                || (flags == 4 && algorithm != b"rsa-sha2-512")
                || flags == 6)
        {
            return Err(unverified());
        }
        Ok(())
    }
}

fn probe_command(
    plan: &SpawnPlan,
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Result<std::process::Command> {
    let environment = environment
        .iter()
        .filter(|(name, _)| !helper_variable(name))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<HashMap<_, _>>();
    #[cfg(unix)]
    let mut command = crate::sandbox_spawn::probe_command_for_plan(
        plan,
        program.as_os_str(),
        args,
        cwd,
        &environment,
    )
    .map_err(|_| unverified())?;
    #[cfg(windows)]
    let mut command = {
        if !matches!(
            plan,
            SpawnPlan::Unsandboxed | SpawnPlan::Unenforced { .. } | SpawnPlan::Host { .. }
        ) {
            return Err(unverified());
        }
        let mut command = std::process::Command::new(program);
        command.args(args).current_dir(cwd);
        command
    };
    // apply_to_command retains policy-required environment, but a helper probe
    // must not inherit daemon secrets or helper endpoints from the parent.
    let required = command
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
        .collect::<Vec<_>>();
    command.env_clear();
    // Without ProgramData, the ssh.exe in Windows exits before it reads its
    // options. A sandboxed probe gets the same variables from its sandbox.
    #[cfg(windows)]
    command.envs(
        std::env::vars_os()
            .filter(|(name, _)| crate::sandbox_spawn::sandbox_base_environment_key(name)),
    );
    command.envs(&environment).envs(required);
    command
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_ASKPASS")
        .env_remove("SUDO_ASKPASS")
        .env_remove("GIT_ASKPASS");
    Ok(command)
}

#[cfg(feature = "test-hooks")]
fn configuration_command(
    plan: &SpawnPlan,
    ssh: &Path,
    argv: &[String],
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Result<std::process::Command> {
    let mut args = vec![OsString::from("-G")];
    args.extend(argv.iter().skip(1).map(OsString::from));
    probe_command(plan, ssh, &args, cwd, environment)
}

/// Exercise the production config-probe construction with the native launcher,
/// without needing a live agent connection or an approval backend.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn config_probe_for_test(
    plan: &SpawnPlan,
    ssh: &Path,
    argv: Vec<String>,
    cwd: PathBuf,
    environment: &HashMap<String, String>,
    home: &Path,
) -> Result<Login> {
    // Large debug AFT launchers load slowly under dyld in macOS VMs. Only this
    // debug fixture allows extra startup time; production probes keep five seconds.
    let timeout = if cfg!(all(debug_assertions, target_os = "macos")) {
        15
    } else {
        5
    };
    let output = run_probe_with_timeout(
        configuration_command(plan, ssh, &argv, &cwd, environment)?,
        false,
        std::time::Duration::from_secs(timeout),
    )?;
    parse_config(&output, argv, cwd, home)
}

fn run_probe(command: std::process::Command, stderr: bool) -> Result<Vec<u8>> {
    run_probe_with_timeout(command, stderr, std::time::Duration::from_secs(5))
}

fn run_probe_with_timeout(
    mut command: std::process::Command,
    stderr: bool,
    timeout: std::time::Duration,
) -> Result<Vec<u8>> {
    use crate::process_spawn::CommandExt as _;
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    let job = probe_job(&mut command)?;
    let mut child = command.spawn_locked().map_err(|_| unverified())?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                job.as_raw_handle(),
                child.as_raw_handle(),
            )
        } == 0
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unverified());
        }
        super::windows_job::WindowsJob::new()
            .map_err(|_| unverified())?
            .assign_and_resume(&mut child)
            .map_err(|_| unverified())?;
    }
    let overflow = Arc::new(AtomicBool::new(false));
    let read = |mut stream: Box<dyn Read + Send>, overflow: Arc<AtomicBool>| {
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut buffer = [0; 8192];
            loop {
                let n = stream.read(&mut buffer).ok()?;
                if n == 0 {
                    return Some(output);
                }
                if output.len() + n > MAX_PACKET {
                    overflow.store(true, Ordering::Release);
                    return None;
                }
                output.extend_from_slice(&buffer[..n]);
            }
        })
    };
    let out = read(
        Box::new(child.stdout.take().ok_or_else(unverified)?),
        overflow.clone(),
    );
    let err = read(
        Box::new(child.stderr.take().ok_or_else(unverified)?),
        overflow.clone(),
    );
    let start = Instant::now();
    let success = loop {
        if overflow.load(Ordering::Acquire) || start.elapsed() > timeout {
            break false;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break false,
        }
    };
    // The probe has its own session; descendants from Match exec must not keep
    // its output pipes (or sandbox authority) alive after the lookup finishes.
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    #[cfg(windows)]
    drop(job); // KILL_ON_JOB_CLOSE also closes pipes held by Match exec children.
    let out = out.join().ok().flatten();
    let err = err.join().ok().flatten();
    if !success || overflow.load(Ordering::Acquire) {
        #[cfg(feature = "test-hooks")]
        eprintln!(
            "ssh probe failed (success={success}, elapsed={:?}, overflow={}): {}",
            start.elapsed(),
            overflow.load(Ordering::Acquire),
            String::from_utf8_lossy(err.as_deref().unwrap_or_default())
        );
        return Err(unverified());
    }
    if stderr {
        err.ok_or_else(unverified)
    } else {
        out.ok_or_else(unverified)
    }
}

#[cfg(windows)]
fn probe_job(command: &mut std::process::Command) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    };
    use windows_sys::Win32::System::JobObjects::*;
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(unverified());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(unverified());
    }
    Ok(job)
}

use aft_net::local_secret::process_arguments::process_arguments;

#[cfg(test)]
mod tests {
    use super::*;
    use known_hosts::{test_key, test_signature};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn login() -> Login {
        Login {
            target: SshTarget {
                user: "alice".into(),
                host: "host".into(),
                port: 22,
            },
            argv: vec!["ssh".into(), "alice@host".into()],
            cwd: PathBuf::from("/work/sub"),
            identity_files: vec![],
        }
    }
    fn payload(
        key: &[u8],
        session: &[u8],
        user: &[u8],
        service: &[u8],
        method: &[u8],
        algorithm: &[u8],
    ) -> Vec<u8> {
        let mut data = Vec::new();
        put_string(&mut data, session);
        data.push(50);
        put_string(&mut data, user);
        put_string(&mut data, service);
        put_string(&mut data, method);
        data.push(1);
        put_string(&mut data, algorithm);
        put_string(&mut data, key);
        data
    }
    fn auth(key: &[u8]) -> Vec<u8> {
        payload(
            key,
            b"session",
            b"alice",
            b"ssh-connection",
            b"publickey",
            b"ssh-ed25519",
        )
    }
    fn bound(key: &[u8]) -> State {
        let (host, host_key) = test_key(9);
        let mut state = State {
            identities: vec![Identity {
                public_key: key.to_vec(),
                comment: "key".into(),
            }],
            ..State::default()
        };
        assert!(state
            .bind(
                &host_key,
                b"session",
                &test_signature(&host, b"session"),
                false,
                true
            )
            .is_ok());
        state
    }
    struct Signer {
        seed: u8,
        calls: AtomicUsize,
    }
    impl Backend for Signer {
        fn identities<'a>(&'a self, _: &'a Login) -> BackendFuture<'a, Vec<Identity>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn sign<'a>(
            &'a self,
            _: &'a Login,
            _: &'a [u8],
            data: &'a [u8],
            _: u32,
            deliver: &'a mut Delivery<'_>,
        ) -> BackendFuture<'a, ()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if self.seed == 0 {
                    let mut signature = Vec::new();
                    put_string(&mut signature, b"ssh-dss");
                    put_string(&mut signature, b"unsupported signature");
                    return deliver(&signature);
                }
                deliver(&test_signature(&test_key(self.seed).0, data))
            })
        }
        fn refused(&self, _: Refusal<'_>) {}
    }

    #[test]
    fn windows_and_unix_banners_require_openssh_8_9() {
        for good in [
            "OpenSSH_8.9p1, OpenSSL 3.0.2",
            "OpenSSH_9.0",
            "OpenSSH_10.6p1, OpenSSL 3.5.9",
            include_str!("../../../aft/tests/fixtures/ssh-version/windows-ssh-v.txt"),
            "OpenSSH_9.6p1 Ubuntu-3ubuntu13.16, OpenSSL 3.0.13\n",
        ] {
            assert!(supported_version(good.as_bytes()), "{good}");
        }
        for bad in [
            "OpenSSH_8.8p1",
            "OpenSSH_for_Windows_8.1p1",
            "Dropbear_2024.85",
            "wrapper OpenSSH_9.0",
            "OpenSSH_9.x",
            "OpenSSH_9.0evil",
            "OpenSSH_.9",
            "",
            "warning: x\nOpenSSH_9.6p1",
        ] {
            assert!(!supported_version(bad.as_bytes()), "{bad}");
        }
    }

    #[test]
    fn version_probe_is_once_per_verified_file_identity_including_refusals() {
        let cache = VersionCache::default();
        let count = AtomicUsize::new(0);
        for inode in [1, 1, 2, 2] {
            let result = cache.check(FileIdentity { device: 1, inode }, || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(if inode == 1 {
                    b"OpenSSH_9.0".to_vec()
                } else {
                    b"unknown".to_vec()
                })
            });
            assert_eq!(result.is_ok(), inode == 1);
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unsupported_requests_are_classified_without_a_trusted_ssh() {
        for opcode in [1, 7, 8, 9, 17, 18, 19, 22, 23, 25, 26, 255] {
            assert!(matches!(
                classify(&[opcode]),
                Err(Refusal::SshAgentRequestRefused)
            ));
        }
        let mut extension = vec![27];
        put_string(&mut extension, b"unknown@fixture");
        assert!(matches!(
            classify(&extension),
            Err(Refusal::SshAgentRequestRefused)
        ));
        assert!(matches!(classify(&[11]), Ok(Operation::List)));
    }

    #[test]
    fn session_and_leader_checks_precede_operation_and_image_checks() {
        let image_checks = AtomicUsize::new(0);
        for packet in [vec![18], vec![19], vec![22], vec![11]] {
            let result = admit_request(
                &packet,
                || Err(unverified()),
                || {
                    image_checks.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            );
            assert!(matches!(
                result,
                Err(Refusal::SecretCallerUnverified { .. })
            ));
        }
        for opcode in [18, 19, 22] {
            let packet = [opcode];
            let result = admit_request(
                &packet,
                || Ok(()),
                || {
                    image_checks.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(unverified())
                },
            );
            assert!(matches!(result, Err(Refusal::SshAgentRequestRefused)));
        }
        assert_eq!(image_checks.load(Ordering::SeqCst), 0);
        assert!(admit_request(&[11], || Ok(()), || Err::<(), _>(unverified())).is_err());
    }

    #[test]
    fn another_program_of_the_call_is_told_apart_from_an_outside_caller() {
        assert!(other_program(Ok(()), || unreachable!()).is_ok());
        assert!(matches!(
            other_program(Err(unverified()), || Ok(())),
            Err(Refusal::SecretProgramNotServed { .. })
        ));
        assert!(matches!(
            other_program(Err(unverified()), || Err(unverified())),
            Err(Refusal::SecretCallerUnverified { .. })
        ));
    }

    #[test]
    fn forwarded_failed_unknown_and_second_binds_end_the_connection() {
        let (host, key) = test_key(9);
        let signature = test_signature(&host, b"session");
        let mut state = State::default();
        assert!(matches!(
            state.bind(&key, b"session", &signature, true, true),
            Err(BindError::Refusal(Refusal::SshForwardedRefused))
        ));
        assert!(state.ended);
        assert!(state
            .bind(&key, b"session", &signature, false, true)
            .is_err());
        let mut state = State::default();
        assert!(matches!(
            state.bind(&key, b"session", b"invalid", false, true),
            Err(BindError::Refusal(_))
        ));
        assert!(state.ended);
        let mut state = State::default();
        assert!(matches!(
            state.bind(&key, b"session", &signature, false, false),
            Err(BindError::Host)
        ));
        assert!(state.ended);
        let mut state = State::default();
        assert!(state
            .bind(&key, b"session", &signature, false, true)
            .is_ok());
        assert!(state
            .bind(&key, b"session", &signature, false, true)
            .is_err());
        assert!(state.ended);
    }

    #[tokio::test]
    async fn only_bound_exact_login_payloads_reach_the_signer() {
        let (_, key) = test_key(1);
        let (_, other) = test_key(2);
        let signer = Signer {
            seed: 1,
            calls: AtomicUsize::new(0),
        };
        let login = login();
        let state = bound(&key);
        for data in [
            payload(
                &key,
                b"another session",
                b"alice",
                b"ssh-connection",
                b"publickey",
                b"ssh-ed25519",
            ),
            payload(
                &key,
                b"session",
                b"bob",
                b"ssh-connection",
                b"publickey",
                b"ssh-ed25519",
            ),
            payload(
                &key,
                b"session",
                b"alice",
                b"other-service",
                b"publickey",
                b"ssh-ed25519",
            ),
            payload(
                &key,
                b"session",
                b"alice",
                b"ssh-connection",
                b"password",
                b"ssh-ed25519",
            ),
            payload(
                &key,
                b"session",
                b"alice",
                b"ssh-connection",
                b"publickey",
                b"ssh-rsa",
            ),
            auth(&other),
            [auth(&key), vec![0]].concat(),
            b"SSHSIG".to_vec(),
        ] {
            assert!(state
                .test_sign(&signer, &login, &key, &data, 0)
                .await
                .is_err());
        }
        let unbound = State {
            session: None,
            ..bound(&key)
        };
        assert!(unbound
            .test_sign(&signer, &login, &key, &auth(&key), 0)
            .await
            .is_err());
        assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
        assert!(state
            .test_sign(&signer, &login, &key, &auth(&key), 0)
            .await
            .is_ok());
        assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn hostbound_auth_requires_exact_bound_host_key_and_no_trailing_bytes() {
        let (_, key) = test_key(1);
        let (_, other_host) = test_key(8);
        let state = bound(&key);
        let login = login();
        let signer = Signer {
            seed: 1,
            calls: AtomicUsize::new(0),
        };
        let prefix = payload(
            &key,
            b"session",
            b"alice",
            b"ssh-connection",
            b"publickey-hostbound-v00@openssh.com",
            b"ssh-ed25519",
        );
        let mut good = prefix.clone();
        put_string(&mut good, state.host_key.as_deref().unwrap());
        let mut wrong_host = prefix.clone();
        put_string(&mut wrong_host, &other_host);
        let mut trailing = good.clone();
        trailing.push(0);
        for bad in [prefix, wrong_host, trailing] {
            assert!(state
                .test_sign(&signer, &login, &key, &bad, 0)
                .await
                .is_err());
        }
        let unbound = State {
            session: None,
            host_key: None,
            ..bound(&key)
        };
        assert!(unbound
            .test_sign(&signer, &login, &key, &good, 0)
            .await
            .is_err());
        assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
        assert!(state
            .test_sign(&signer, &login, &key, &good, 0)
            .await
            .is_ok());
        assert!(state
            .test_sign(&signer, &login, &key, &auth(&key), 0)
            .await
            .is_ok());
        assert_eq!(signer.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_backend_signature_from_a_different_key_returns_nothing() {
        let (_, key) = test_key(1);
        let signer = Signer {
            seed: 2,
            calls: AtomicUsize::new(0),
        };
        let result = bound(&key)
            .test_sign(&signer, &login(), &key, &auth(&key), 0)
            .await;
        let Err(SignError::Refusal(refusal)) = result else {
            panic!("{result:?}");
        };
        assert_eq!(
            refusal.render(),
            "The signature for this login was not valid, so nothing was sent."
        );
        assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_signature_that_does_not_reach_ssh_is_no_unreadable_typed_secret() {
        let (_, key) = test_key(1);
        let signer = Signer {
            seed: 1,
            calls: AtomicUsize::new(0),
        };
        let result = bound(&key)
            .sign(&signer, &login(), &key, &auth(&key), 0, &mut |_| {
                Err(Refusal::SecretNotDelivered)
            })
            .await;
        let Err(SignError::Refusal(refusal)) = result else {
            panic!("{result:?}");
        };
        assert_eq!(
            refusal.render(),
            "AFT could not hand the secret to ssh, so nothing was sent; run the command again."
        );
    }

    #[tokio::test]
    async fn unsupported_keys_and_signatures_use_the_key_type_refusal() {
        let mut unsupported = Vec::new();
        put_string(&mut unsupported, b"ssh-dss");
        put_string(&mut unsupported, b"public key");
        let mut state = State::default();
        assert!(
            matches!(state.bind(&unsupported, b"session", &unsupported, false, true), Err(BindError::Unsupported(ref algorithm)) if algorithm == "ssh-dss")
        );
        assert!(state.ended);
        let signer = Signer {
            seed: 0,
            calls: AtomicUsize::new(0),
        };
        let data = payload(
            &unsupported,
            b"session",
            b"alice",
            b"ssh-connection",
            b"publickey",
            b"ssh-dss",
        );
        assert_eq!(
            bound(&unsupported)
                .test_sign(&signer, &login(), &unsupported, &data, 0)
                .await,
            Err(SignError::Unsupported("ssh-dss".into()))
        );
        assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
        let (_, key) = test_key(1);
        assert_eq!(
            bound(&key)
                .test_sign(&signer, &login(), &key, &auth(&key), 0)
                .await,
            Err(SignError::Unsupported("ssh-dss".into()))
        );
        assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
    }

    struct GuardedSigner {
        live: Arc<std::sync::RwLock<bool>>,
    }
    impl Backend for GuardedSigner {
        fn identities<'a>(&'a self, _: &'a Login) -> BackendFuture<'a, Vec<Identity>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn sign<'a>(
            &'a self,
            _: &'a Login,
            _: &'a [u8],
            data: &'a [u8],
            _: u32,
            deliver: &'a mut Delivery<'_>,
        ) -> BackendFuture<'a, ()> {
            Box::pin(async move {
                let guard = self.live.read().unwrap();
                if !*guard {
                    return Err(Refusal::nothing(Program::Ssh, NothingGiven::AskerEnded));
                }
                let result = deliver(&test_signature(&test_key(1).0, data));
                drop(guard);
                result
            })
        }
        fn refused(&self, _: Refusal<'_>) {}
    }

    #[tokio::test]
    async fn authorization_guard_covers_socket_delivery_and_earlier_revocation_sends_nothing() {
        use std::{
            io::{Read, Write},
            net::{TcpListener, TcpStream},
            sync::{mpsc, RwLock},
            time::Duration,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut writer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut reader, _) = listener.accept().unwrap();
        let live = Arc::new(RwLock::new(true));
        let backend = GuardedSigner { live: live.clone() };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let (revoked_tx, revoked_rx) = mpsc::channel();
        // Keep the completion receiver alive after the delivery callback returns.
        let revoked_rx = Arc::new(Mutex::new(revoked_rx));
        let during_delivery = revoked_rx.clone();
        let revoker = std::thread::spawn(move || {
            entered_rx.recv().unwrap();
            attempt_tx.send(()).unwrap();
            *live.write().unwrap() = false;
            revoked_tx.send(()).unwrap();
        });
        let (_, key) = test_key(1);
        let data = auth(&key);
        let mut sink = writer.try_clone().unwrap();
        bound(&key)
            .sign(&backend, &login(), &key, &data, 0, &mut move |signature| {
                entered_tx.send(()).unwrap();
                attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(matches!(
                    during_delivery
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                sink.write_all(signature).unwrap();
                Ok(())
            })
            .await
            .unwrap();
        revoked_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        revoker.join().unwrap();
        let expected = test_signature(&test_key(1).0, &data);
        reader
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut received = vec![0; expected.len()];
        reader.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
        let mut called = false;
        let result = bound(&key)
            .sign(&backend, &login(), &key, &data, 0, &mut |signature| {
                called = true;
                writer.write_all(signature).unwrap();
                Ok(())
            })
            .await;
        assert_eq!(
            result,
            Err(SignError::Refusal(Refusal::nothing(
                Program::Ssh,
                NothingGiven::AskerEnded
            )))
        );
        assert!(!called);
        reader.set_nonblocking(true).unwrap();
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn identityfile_home_and_relative_paths_use_the_connecting_process() {
        let cwd = PathBuf::from("/work/sub");
        let home = PathBuf::from("/users/alice");
        let login = parse_config(b"user bob\nhostname destination\nport 2222\nidentityfile ./k\nidentityfile ~/.ssh/id_ed25519\n", vec!["ssh".into(), "alias".into()], cwd.clone(), &home).unwrap();
        assert_eq!(
            login.target,
            SshTarget {
                user: "bob".into(),
                host: "destination".into(),
                port: 2222
            }
        );
        assert_eq!(
            login.identity_files,
            vec![cwd.join("./k"), home.join(".ssh/id_ed25519")]
        );
    }

    #[test]
    fn kernel_arguments_and_cwd_match_the_running_process() {
        let (argv, cwd) = process_arguments(std::process::id()).expect("kernel process metadata");
        assert_eq!(argv, std::env::args().collect::<Vec<_>>());
        assert_eq!(cwd, std::env::current_dir().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn config_probe_removes_helpers_and_uses_g_first_in_the_peer_cwd() {
        let scratch = crate::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let dir = tempfile::tempdir_in(scratch).unwrap();
        let config = dir.path().join("config");
        std::fs::write(
            &config,
            "Host alias\n HostName host\n User alice\n Port 2222\n IdentityFile ./k\n",
        )
        .unwrap();
        let mut environment: HashMap<String, String> = HashMap::from([
            ("SSH_AUTH_SOCK".into(), "private".into()),
            ("SSH_ASKPASS".into(), "private".into()),
            ("GIT_CONFIG_COUNT".into(), "2".into()),
        ]);
        environment.retain(|k, _| !helper_variable(k));
        let args = [
            OsString::from("-G"),
            OsString::from("-F"),
            config.into_os_string(),
            OsString::from("alias"),
        ];
        let command = probe_command(
            &SpawnPlan::Unsandboxed,
            Path::new("/usr/bin/ssh"),
            &args,
            dir.path(),
            &environment,
        )
        .unwrap();
        assert_eq!(command.get_current_dir(), Some(dir.path()));
        assert_eq!(command.get_args().next(), Some(std::ffi::OsStr::new("-G")));
        for key in [
            "SSH_AUTH_SOCK",
            "SSH_ASKPASS",
            "SUDO_ASKPASS",
            "GIT_ASKPASS",
            "GIT_CONFIG_COUNT",
        ] {
            assert!(!command.get_envs().any(|(k, v)| k == key && v.is_some()));
        }
        let output = run_probe(command, false).unwrap();
        let parsed = parse_config(
            &output,
            vec!["ssh".into(), "alias".into()],
            dir.path().to_path_buf(),
            dir.path(),
        )
        .unwrap();
        assert_eq!(parsed.target.user, "alice");
        assert_eq!(parsed.target.host, "host");
        assert_eq!(parsed.target.port, 2222);
        assert_eq!(parsed.identity_files, vec![dir.path().join("./k")]);
    }
}
