//! Launch-only secret state. Credentials are attached to a prepared task in
//! memory and applied at exec, never to its persisted environment snapshot.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use std::sync::Mutex;

use crate::protocol::Response;
#[cfg(unix)]
use crate::sandbox_spawn::SandboxHost;
use crate::sandbox_spawn::SpawnPlan;
#[cfg(unix)]
use crate::sandbox_spawn::{RequestedSandboxTier, SandboxRequirement, SandboxTaskKind};
use crate::secret::{SecretVault, UnavailableVault};
use aft_net::secret_proxy::{ProxyConfig, SecretProxy};

#[path = "secrets_ssh.rs"]
mod ssh;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(in crate::bash_background) use ssh::RecoveryPolicy as SshPolicy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "secrets_recovery.rs"]
mod recovery;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
#[path = "secrets_windows_ssh.rs"]
pub(crate) mod windows_ssh;
#[cfg(all(unix, any(test, feature = "test-support")))]
#[doc(hidden)]
pub use ssh::{with_test_setup as with_ssh_test_setup, TestSetup as SshTestSetup};
#[cfg(any(test, feature = "test-support"))]
#[path = "secrets_test_sources.rs"]
#[doc(hidden)]
pub mod test_sources;
#[cfg(all(windows, any(test, feature = "test-support")))]
#[path = "secrets_windows_test_support.rs"]
#[doc(hidden)]
pub mod windows_test_support;

#[doc(hidden)]
pub const REMOTE_REFUSED: &str = "Secret placeholders stay local; remote commands cannot use them.";
#[doc(hidden)]
pub const ENV_CONFLICT: &str =
    "Remove proxy overrides before running a command with secret placeholders. If a proxy is required, ask the person to arrange an approved connection.";
pub(crate) const PROXY_UNAVAILABLE: &str =
    "The secret proxy or its trust bundle could not be prepared; no command was started.";

pub(crate) const PROXY_KEYS: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
pub(crate) const REMOVE_KEYS: [&str; 4] = ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"];
pub(crate) const TRUST_KEYS: [&str; 5] = [
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];

thread_local! {
    static LOCAL_CALL: std::cell::RefCell<Option<crate::local_secret::eligibility::EligibleCall>> = const { std::cell::RefCell::new(None) };
    static GIT_CONTEXT: std::cell::RefCell<Option<(crate::local_secret::approval::Context, crate::local_secret::cards::CardDb)>> = const { std::cell::RefCell::new(None) };
}

pub struct GitContextScope(
    Option<(
        crate::local_secret::approval::Context,
        crate::local_secret::cards::CardDb,
    )>,
);
impl Drop for GitContextScope {
    fn drop(&mut self) {
        GIT_CONTEXT.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}
pub fn git_context_scope(
    context: crate::local_secret::approval::Context,
    db: crate::local_secret::cards::CardDb,
) -> GitContextScope {
    GitContextScope(GIT_CONTEXT.with(|slot| slot.replace(Some((context, db)))))
}

pub struct LocalCallScope(Option<crate::local_secret::eligibility::EligibleCall>);

impl Drop for LocalCallScope {
    fn drop(&mut self) {
        LOCAL_CALL.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// The synchronous shell spawn consumes the eligibility decision made before
/// environment merging; it must not infer a new decision from the merged env.
pub fn local_call_scope(
    call: Option<crate::local_secret::eligibility::EligibleCall>,
) -> LocalCallScope {
    LocalCallScope(LOCAL_CALL.with(|slot| slot.replace(call)))
}

pub(crate) fn prepare_local(
    plan: &mut SpawnPlan,
    task: &super::persistence::ResolvedTask,
    command: &str,
    env: &HashMap<String, String>,
    workdir: &Path,
) -> Result<Option<SharedRuntime>, String> {
    let Some(call) = LOCAL_CALL.with(|slot| slot.borrow().clone()) else {
        return Ok(None);
    };
    if !plan.takes_local_delivery() {
        return Ok(None);
    }
    let ssh_disconnect = Arc::new(super::ssh_disconnect::Observation::default());
    // This setup is only for local piped tasks. PTYs cannot identify stderr.
    let approval_waits = GIT_CONTEXT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let (context, _) = slot.as_mut()?;
        context.task_id = Some(task.paths.task_id.clone());
        let paths = task.paths.clone();
        let observation = ssh_disconnect.clone();
        context.approval_waits = Some(
            aft_net::local_secret::approval_wait::ApprovalWaits::observing_ssh_filings(move || {
                observation.filed(&paths);
            }),
        );
        context.approval_waits.clone()
    });
    let (caller_git, remote_https, rejected_git) = match resolve_remote_https(plan, env, workdir) {
        Ok((caller_git, remote)) => (Some(caller_git), Some(remote), None),
        Err(rejected) => (None, None, rejected),
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let git_policy = caller_git
        .as_ref()
        .zip(remote_https.as_ref())
        .map(|(caller_git, https)| super::secret_handover::GitPolicy {
            caller_git: super::secret_handover::Image::capture(caller_git),
            caller_https: super::secret_handover::Image::capture(https),
        });
    let source_git = caller_git.as_ref().and_then(|caller_git| {
        crate::secret_proxy::git_helper::SourceGit::select(caller_git, git_trust_plan(plan))
    });
    #[cfg(any(test, feature = "test-support"))]
    let test_sources = test_sources::current();
    #[cfg(any(test, feature = "test-support"))]
    let test_git_sources = test_sources.as_ref().and_then(|setup| {
        caller_git.as_ref()?;
        let (context, db) = GIT_CONTEXT.with(|slot| slot.borrow().clone())?;
        crate::secret_proxy::GitSources::with_test_sources(
            context,
            db,
            call.scopes.lifetime.stamp(),
            source_git.clone(),
            setup,
        )
    });
    let sources = GIT_CONTEXT
        .with(|slot| slot.borrow().clone())
        .and_then(|(context, db)| {
            caller_git.as_ref()?;
            crate::secret_proxy::GitSources::production(
                context,
                db,
                call.scopes.lifetime.stamp(),
                source_git,
            )
        });
    #[cfg(any(test, feature = "test-support"))]
    let sources = test_git_sources.or(sources);
    #[cfg(any(test, feature = "test-support"))]
    let test_https_port = test_sources
        .as_ref()
        .and_then(|setup| setup.https.as_ref())
        .map(|upstream| upstream.address.port())
        .or_else(|| TEST_HTTPS_PORT.with(std::cell::Cell::get));
    #[cfg(not(any(test, feature = "test-support")))]
    let test_https_port = None;
    let config = ProxyConfig::new(
        vault(),
        call.scopes.authorization.clone(),
        call.scopes.lifetime.clone(),
        Vec::new(),
        crate::secret::call_context::current_secret_consent_context(),
        test_https_port,
        task.paths.task_id.clone(),
    );
    let schannel_git = cfg!(windows)
        && remote_https
            .as_ref()
            .is_some_and(|helper| is_git_for_windows_helper(helper.path()));
    let delivery = crate::secret_proxy::LocalDelivery::new(remote_https)
        .with_rejected_git(rejected_git)
        .with_sources(
            sources.map(|sources| Arc::new(sources) as Arc<dyn crate::secret_proxy::GitApproval>),
        );
    #[cfg(any(test, feature = "test-support"))]
    let proxy = match test_sources.and_then(|setup| setup.https) {
        Some(upstream) => {
            SecretProxy::start_local_for_test(config, upstream.tls, delivery).map(|proxy| {
                proxy.test_upstream(&upstream.host, upstream.address);
                proxy
            })
        }
        None => SecretProxy::start_local(config, delivery),
    };
    #[cfg(not(any(test, feature = "test-support")))]
    let proxy = SecretProxy::start_local(config, delivery);
    let proxy = proxy.map_err(|error| unavailable("proxy", &format!("{error:?}")))?;
    let bundle = task.paths.control_dir.join("git-trust.pem");
    write_bundle(&bundle, proxy.ca_pem()).map_err(|error| unavailable("trust bundle", &error))?;
    // The public bundle is read-only and outside the call's writable roots.
    // Host-tier and sandbox-off calls share AFT's OS user and can undo that bit,
    // changing only their own trust. The CA signer stays in daemon memory.
    let read_only = |error: std::io::Error| unavailable("read-only bundle", &error.to_string());
    let mut permissions = std::fs::metadata(&bundle).map_err(read_only)?.permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&bundle, permissions).map_err(read_only)?;
    let runtime = Arc::new(Mutex::new(Runtime {
        ssh: None,
        ended_ssh_lines: Vec::new(),
        approval_waits,
        ssh_disconnect,
        proxy,
        schannel_git,
        bundle: bundle.clone(),
        lifetime: call.scopes.lifetime.clone(),
        authorization: call.scopes.authorization.clone(),
        armed: false,
        local: true,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        continuation: Default::default(),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        git_policy,
    }));
    plan.enable_local_secret_proxy(runtime.lock().unwrap().proxy.address().port(), &bundle)
        .map_err(|()| unavailable("sandbox plan", ""))?;
    runtime.lock().unwrap().ssh = Some(
        ssh::Runtime::prepare(plan, &call, command, env, workdir, &task.paths)
            .map_err(|()| unavailable("ssh", ""))?,
    );
    #[cfg(unix)]
    plan.prepared_task()
        .ok_or_else(|| PROXY_UNAVAILABLE.to_owned())?
        .set_secret_runtime(runtime.clone());
    Ok(Some(runtime))
}

/// The refusal for a failed `step`. The person reads only that the call's
/// sign-ins could not be prepared, so the log has to say why.
fn unavailable(step: &str, error: &str) -> String {
    tracing::warn!(code = %step, error = %error, "a command's sign-ins could not be prepared");
    PROXY_UNAVAILABLE.to_owned()
}

fn resolve_remote_https(
    plan: &SpawnPlan,
    env: &HashMap<String, String>,
    workdir: &Path,
) -> Result<
    (
        crate::local_secret::trusted_binary::TrustedBinary,
        crate::local_secret::trusted_binary::TrustedBinary,
    ),
    Option<PathBuf>,
> {
    use crate::local_secret::{refusal::Program, trusted_binary};
    #[cfg(target_os = "linux")]
    if !git_caller_verifiable(plan) {
        return Err(None);
    }
    let path = env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| std::ffi::OsString::from(value))
        .unwrap_or_else(|| crate::effective_path::effective_path().to_os_string());
    #[cfg(unix)]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let uid = 0;
    #[cfg(unix)]
    let (helper_name, git_name) = ("git-remote-https", "git");
    #[cfg(windows)]
    let (helper_name, git_name) = ("git-remote-https.exe", "git.exe");
    // First Git, then its own helper: a refused first match never selects a
    // different installation or an unrelated remote helper on PATH.
    let caller_git = trusted_binary::resolve_for_plan_with_candidate(
        std::ffi::OsStr::new(git_name),
        &path,
        workdir,
        uid,
        plan,
        Program::Git,
    )
    .map_err(|(path, _)| if cfg!(windows) { None } else { path })?;
    let developer_dir =
        if cfg!(target_os = "macos") && caller_git.path() == Path::new("/usr/bin/git") {
            env.get("DEVELOPER_DIR")
                .map(std::ffi::OsString::from)
                .or_else(|| {
                    // A sandboxed command starts from a clean environment, so
                    // it doesn't see the choice that AFT itself runs with.
                    (plan.local_secret_without_sandbox()
                        && !crate::shell_env_provider::removals(env)
                            .iter()
                            .any(|name| name == "DEVELOPER_DIR"))
                    .then(|| std::env::var_os("DEVELOPER_DIR"))
                    .flatten()
                })
        } else {
            None
        };
    let mut rejected_helper = None;
    if let Some(directory) =
        crate::secret_proxy::git_exec::exec_path(&caller_git, plan, developer_dir.as_deref())
    {
        let candidate = directory.join(helper_name);
        if let Ok(helper) =
            trusted_binary::verify_path_for_plan(&candidate, uid, plan, Program::Git)
        {
            return Ok((caller_git, helper));
        }
        if !cfg!(windows) && candidate.is_file() {
            rejected_helper = Some(candidate);
        }
    }
    let prefix = caller_git
        .path()
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| rejected_helper.clone())?;
    GIT_HELPER_DIRECTORIES
        .into_iter()
        .find_map(|directory| {
            trusted_binary::verify_path_for_plan(
                &prefix.join(directory).join(helper_name),
                uid,
                plan,
                Program::Git,
            )
            .ok()
        })
        .map(|helper| (caller_git, helper))
        .ok_or(rejected_helper)
}

/// Where Git keeps its remote helpers below its installation folder. Git for
/// Windows uses one toolchain folder per architecture: `clangarm64` on ARM64,
/// `mingw64` or `mingw32` on x86.
const GIT_HELPER_DIRECTORIES: [&str; 5] = [
    "libexec/git-core",
    "lib/git-core",
    "clangarm64/libexec/git-core",
    "mingw64/libexec/git-core",
    "mingw32/libexec/git-core",
];

/// Whether this helper belongs to Git for Windows, which knows the Windows TLS
/// backend. Its toolchain folder tells: a protected Cygwin Git passes the same
/// trust check, but knows only OpenSSL and would fail on that setting.
fn is_git_for_windows_helper(helper: &Path) -> bool {
    helper.components().any(|component| {
        ["clangarm64", "mingw64", "mingw32"]
            .iter()
            .any(|toolchain| component.as_os_str().eq_ignore_ascii_case(toolchain))
    })
}

fn git_trust_plan(plan: &SpawnPlan) -> SpawnPlan {
    #[cfg(unix)]
    if let SpawnPlan::Prepared { plan, .. } = plan {
        return git_trust_plan(plan);
    }
    plan.clone()
}

#[cfg(target_os = "linux")]
fn git_caller_verifiable(plan: &SpawnPlan) -> bool {
    match plan {
        SpawnPlan::Prepared { plan, .. } => git_caller_verifiable(plan),
        SpawnPlan::Unenforced { .. } => false,
        SpawnPlan::Launcher { profile, .. } => !matches!(
            profile.mode,
            crate::config::SandboxMode::Standard | crate::config::SandboxMode::Credentials
        ),
        _ => true,
    }
}

pub fn labels(command: &str) -> Vec<String> {
    let mut labels = Vec::new();
    for placeholder in secret_rules::placeholder::scan(command) {
        if !labels.iter().any(|label| label == placeholder.label) {
            labels.push(placeholder.label.to_owned());
        }
    }
    labels
}

#[doc(hidden)]
pub fn env_conflicts(env: &HashMap<String, String>) -> bool {
    PROXY_KEYS
        .iter()
        .chain(REMOVE_KEYS.iter())
        .any(|key| env.contains_key(*key))
}

#[doc(hidden)]
pub fn vault() -> Arc<dyn SecretVault> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(vault) = TEST_VAULT.with(|slot| slot.borrow().clone()) {
        return vault;
    }
    match crate::secret::transport::for_current_command() {
        Some(transport) => Arc::new(crate::secret::SubcSecretVault::new(Arc::new(transport))),
        None => Arc::new(UnavailableVault),
    }
}

#[doc(hidden)]
pub fn refusal(id: &str, labels: &[String], code: &str, message: &str) -> Response {
    let vault = vault();
    let scope =
        crate::secret::call_context::current_secret_audit_scope().map(|scope| scope.to_scope_ref());
    for label in labels {
        let mut record = secret_rules::audit::AuditRecordV1::new(
            crate::secret::now_ms(),
            label,
            secret_rules::audit::Decision::Refused,
            secret_rules::audit::AuditReason::Refused,
            id,
            id,
        );
        record.scope = scope.clone();
        let _ = vault.audit(&record);
    }
    Response::error(id, code, message)
}

#[cfg(unix)]
#[doc(hidden)]
pub struct Preflight {
    pub(crate) plan: SpawnPlan,
    pub(crate) task: Option<super::persistence::ResolvedTask>,
    pub(crate) key_raised_sandbox: bool,
    requirement: SandboxRequirement,
}

#[cfg(unix)]
impl Drop for Preflight {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            self.plan.cleanup_unspawned();
            let _ = super::persistence::delete_resolved_task(&task);
        }
    }
}

#[cfg(unix)]
#[doc(hidden)]
pub fn preflight(
    ctx: &dyn SandboxHost,
    session: &str,
    pty: bool,
    background: bool,
    requirement: SandboxRequirement,
) -> Result<Preflight, String> {
    let task = super::persistence::allocate_task_layout(&super::task_storage_dir(ctx), session)
        .map_err(|error| {
            requirement.refusal_message(format!(
                "the task artifact directory could not be created: {error}"
            ))
        })?;
    let principal = crate::sandbox_spawn::current_authenticated_principal();
    let (plan, key_raised_sandbox) = crate::sandbox_spawn::resolve_command_sandbox_spawn_with_raise(
        ctx,
        &principal,
        RequestedSandboxTier::Native,
        if pty {
            SandboxTaskKind::BashPty
        } else if background {
            SandboxTaskKind::BashBackground
        } else {
            SandboxTaskKind::BashForeground
        },
        &task.paths.io_dir,
        None,
        Some(requirement),
    );
    let preflight = Preflight {
        plan,
        task: Some(task),
        key_raised_sandbox,
        requirement,
    };
    if let Some(message) = preflight.plan.refusal_message() {
        return Err(message.to_owned());
    }
    Ok(preflight)
}

pub(crate) type SharedRuntime = Arc<Mutex<Runtime>>;

#[path = "secrets_types.rs"]
pub(crate) mod secrets_types;
pub(crate) use secrets_types::Runtime;
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
#[doc(hidden)]
pub use secrets_types::Runtime as RuntimeForTest;
impl Runtime {
    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    pub fn local_for_https_proof(
        proxy: SecretProxy,
        bundle: PathBuf,
        scope: crate::secret::SecretScope,
    ) -> SharedRuntime {
        Arc::new(Mutex::new(Self {
            ssh: None,
            ended_ssh_lines: Vec::new(),
            approval_waits: None,
            ssh_disconnect: Default::default(),
            proxy,
            schannel_git: false,
            bundle,
            lifetime: scope.clone(),
            authorization: scope,
            armed: false,
            local: true,
            continuation: Default::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            git_policy: None,
        }))
    }

    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    pub fn configure_command_for_test(&self, command: &mut std::process::Command) {
        self.configure_command(command, &HashMap::new());
    }

    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    pub fn arm_for_test(&mut self, pid: u32) -> Result<(), String> {
        self.arm(pid)
    }

    /// These lines stay available after `stop`.
    pub(crate) fn approval_status(&self) -> Vec<String> {
        let mut status = self.proxy.approval_status();
        match &self.ssh {
            Some(ssh) => status.extend(ssh.status()),
            None => status.extend_from_slice(&self.ended_ssh_lines),
        }
        status
    }

    pub(crate) fn saved_key_lines(&self) -> Vec<String> {
        self.proxy.saved_key_lines()
    }

    pub(crate) fn has_open_approval_card(&self) -> bool {
        self.proxy.has_open_saved_key_card()
            || self.approval_waits.as_ref().is_some_and(|waits| {
                waits.has_open_card(crate::secret::vault::now_ms().min(i64::MAX as u64) as i64)
            })
    }

    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub(crate) fn forbidden_loopback_ports(&self) -> Vec<u16> {
        self.proxy.forbidden_loopback_ports().to_vec()
    }

    #[cfg(any(test, all(unix, feature = "test-support")))]
    pub(crate) fn address(&self) -> std::net::SocketAddr {
        self.proxy.address()
    }

    #[cfg(test)]
    pub(crate) fn resources(&self) -> (PathBuf, bool) {
        (self.bundle.clone(), self.proxy.has_signer())
    }
    #[cfg(test)]
    pub(crate) fn is_listening(&self) -> bool {
        self.proxy.is_listening()
    }
    #[cfg(all(test, unix))]
    pub(crate) fn ssh_endpoint(&self) -> Option<PathBuf> {
        Some(self.ssh.as_ref()?.endpoint().to_owned())
    }
    #[cfg(unix)]
    pub(crate) fn arm(&mut self, pid: u32) -> Result<(), String> {
        self.proxy.arm_command(pid).map_err(|reason| {
            #[cfg(test)]
            eprintln!("secret proxy arming failed: {reason:?}");
            #[cfg(not(test))]
            let _ = reason;
            PROXY_UNAVAILABLE.to_owned()
        })?;
        self.arm_ssh()?;
        self.armed = true;
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn arm_job(
        &mut self,
        pid: u32,
        job: Arc<crate::local_secret::windows_job::WindowsJob>,
    ) -> Result<(), String> {
        self.proxy
            .arm_job(pid, job)
            .map_err(|error| unavailable("process", &format!("{error:?}")))?;
        self.arm_ssh()?;
        self.armed = true;
        Ok(())
    }

    /// The capability that lets this call's sandbox open its own agent pipe.
    #[cfg(windows)]
    pub(crate) fn capability(
        &self,
    ) -> Option<Arc<crate::local_secret::windows_job::CallCapability>> {
        self.ssh.as_ref()?.capability()
    }

    /// The ssh client that can use this call's agent, if AFT could verify one.
    #[cfg(windows)]
    pub(crate) fn ssh_client(&self) -> Option<windows_ssh::SshClient> {
        self.ssh.as_ref()?.client()
    }

    pub(crate) fn is_local(&self) -> bool {
        self.local
    }

    fn arm_ssh(&self) -> Result<(), String> {
        if let Some(ssh) = &self.ssh {
            ssh.arm(
                self.proxy
                    .local_call_session()
                    .ok_or_else(|| PROXY_UNAVAILABLE.to_owned())?,
            )
            .map_err(|_| PROXY_UNAVAILABLE.to_owned())?;
        }
        Ok(())
    }

    pub(crate) fn configure_command(
        &self,
        command: &mut std::process::Command,
        base: &HashMap<String, String>,
    ) {
        command.envs(self.exec_environment_with(base));
        if self.is_local() {
            command.env_remove("GIT_ASKPASS").env_remove("SSH_ASKPASS");
        }
    }

    /// `path` with this call's ssh starter first, or `None` if the call has none.
    #[cfg(unix)]
    pub(crate) fn path_with_starter(&self, path: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
        self.ssh.as_ref()?.path_with_starter(path)
    }

    /// What the sandbox launcher needs so that this call's ssh reaches AFT's agent
    /// where bubblewrap is missing. Gone once the command has started.
    #[cfg(target_os = "linux")]
    pub(crate) fn agent_channel(&self) -> Option<std::os::fd::OwnedFd> {
        self.ssh.as_ref()?.agent_channel()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn ssh_listener(&self) -> Option<&crate::local_secret::helper::Listener> {
        Some(self.ssh.as_ref()?.listener())
    }

    pub(crate) fn note_person_stop(&self) {
        if let Some(waits) = &self.approval_waits {
            waits.note_person_stop();
        }
    }

    pub(crate) fn stop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.continuation.detached() {
            return;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.continuation.stop();
        if let Some(ssh) = self.ssh.take() {
            ssh.stop();
            self.ended_ssh_lines = ssh.status();
        }
        self.proxy.stop();
        #[cfg(windows)]
        if let Ok(metadata) = std::fs::metadata(&self.bundle) {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&self.bundle, permissions);
        }
        let _ = std::fs::remove_file(&self.bundle);
    }

    pub(crate) fn exec_environment_with(
        &self,
        base: &HashMap<String, String>,
    ) -> Vec<(String, String)> {
        let url = self.proxy.proxy_url();
        if self.local {
            let mut environment = base.clone();
            crate::agent_child_env::append_secret_proxy_git_config(
                &mut environment,
                &url,
                &self.bundle,
                self.schannel_git,
            );
            if let Some(ssh) = &self.ssh {
                ssh.inject_environment(&mut environment);
            }
            return environment
                .into_iter()
                .filter(|(key, _)| {
                    key.starts_with("GIT_CONFIG_")
                        || key == "GIT_TERMINAL_PROMPT"
                        || key == "AFT_MANAGED_GIT_PROXY"
                        || key == "SSH_AUTH_SOCK"
                })
                .collect();
        }
        PROXY_KEYS
            .iter()
            .map(|key| ((*key).to_owned(), url.to_string()))
            .chain(TRUST_KEYS.iter().map(|key| {
                (
                    (*key).to_owned(),
                    self.bundle.to_string_lossy().into_owned(),
                )
            }))
            .collect()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
#[doc(hidden)]
pub struct Launch {
    pub(crate) preflight: Preflight,
    pub(crate) runtime: SharedRuntime,
    adopted: bool,
}

#[cfg(unix)]
impl Launch {
    pub(crate) fn spawned(&mut self) {
        self.adopted = self.runtime.lock().unwrap_or_else(|p| p.into_inner()).armed;
    }
}

#[cfg(unix)]
impl Drop for Launch {
    fn drop(&mut self) {
        let mut runtime = self.runtime.lock().unwrap_or_else(|p| p.into_inner());
        if !self.adopted {
            // Prepared payloads can retain runtime references after a failed
            // launch. Only a successfully registered, armed spawn transfers
            // ownership; arming before a later startup failure is not enough.
            runtime.stop();
            self.preflight.plan.cleanup_unspawned();
        }
    }
}

#[cfg(unix)]
#[doc(hidden)]
pub fn authorize(
    id: &str,
    labels: &[String],
    mut preflight: Preflight,
    env: &HashMap<String, String>,
) -> Result<Launch, Response> {
    if env_conflicts(env) {
        return Err(refusal(id, labels, "secrets_env_conflict", ENV_CONFLICT));
    }
    let (scopes, _) = crate::secret::call_context::current_call_scopes().map_err(|reason| {
        outcome_response(
            id,
            labels,
            crate::secret::refuse_ineligible(&labels[0], reason),
        )
    })?;
    let vault = vault();
    let task = preflight.task.as_ref().expect("preflight owns layout");
    let mut config = ProxyConfig::new(
        vault,
        scopes.authorization.clone(),
        scopes.lifetime.clone(),
        labels.to_vec(),
        crate::secret::call_context::current_secret_consent_context(),
        {
            #[cfg(any(test, feature = "test-support"))]
            {
                TEST_HTTPS_PORT.with(std::cell::Cell::get)
            }
            #[cfg(not(any(test, feature = "test-support")))]
            {
                None
            }
        },
        task.paths.task_id.clone(),
    );
    config.forbidden_loopback_ports = preflight.plan.forbidden_loopback_ports();
    let failed = |step: &str, error: &str| {
        refusal(id, labels, "secrets_unavailable", &unavailable(step, error))
    };
    let proxy = start_proxy(config).map_err(|error| failed("proxy", &format!("{error:?}")))?;
    preflight
        .plan
        .enable_secret_proxy(proxy.address().port())
        .map_err(|_| {
            refusal(
                id,
                labels,
                "secrets_sandbox_required",
                &preflight
                    .requirement
                    .refusal_message("the strict sandbox could not enable the vault proxy"),
            )
        })?;
    let bundle = preflight
        .plan
        .temp_dir()
        .ok_or_else(|| {
            refusal(
                id,
                labels,
                "secrets_sandbox_required",
                &preflight.requirement.refusal_message(
                    "the strict sandbox has no private temp directory for the vault trust bundle",
                ),
            )
        })?
        .join("secret-trust.pem");
    write_bundle(&bundle, proxy.ca_pem()).map_err(|error| failed("trust bundle", &error))?;
    Ok(Launch {
        preflight,
        adopted: false,
        runtime: Arc::new(Mutex::new(Runtime {
            ssh: None,
            ended_ssh_lines: Vec::new(),
            approval_waits: None,
            ssh_disconnect: Default::default(),
            proxy,
            schannel_git: false,
            bundle,
            lifetime: scopes.lifetime,
            authorization: scopes.authorization,
            armed: false,
            local: false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            continuation: Default::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            git_policy: None,
        })),
    })
}

#[cfg(all(unix, not(any(test, feature = "test-support"))))]
fn start_proxy(config: ProxyConfig) -> Result<SecretProxy, aft_net::secret_proxy::ProxyError> {
    SecretProxy::start(config)
}

// Only test builds can inject this upstream config. Release launches always
// call SecretProxy::start; neither a tool argument nor a test-only switch can
// select this override.
#[cfg(all(unix, any(test, feature = "test-support")))]
fn start_proxy(config: ProxyConfig) -> Result<SecretProxy, aft_net::secret_proxy::ProxyError> {
    match TEST_UPSTREAM.with(|slot| slot.borrow().clone()) {
        Some(upstream) => SecretProxy::start_for_test(config, upstream),
        None => SecretProxy::start(config),
    }
}

#[cfg(unix)]
fn outcome_response(id: &str, labels: &[String], outcome: crate::secret::LabelOutcome) -> Response {
    match outcome {
        crate::secret::LabelOutcome::Refuse { code, message } => {
            refusal(id, labels, code, &message)
        }
        _ => refusal(id, labels, "secrets_unavailable", PROXY_UNAVAILABLE),
    }
}

/// The error names the source that failed, for the log.
pub(crate) fn write_bundle(path: &Path, ca: &str) -> Result<(), String> {
    const NO_CERTIFICATE: &str = "holds no certificate, or one that can't be read";
    let mut pem = Vec::new();
    let native =
        native_roots().map_err(|()| "the system's certificate list can't be read".to_owned())?;
    append_public_certificates(&mut pem, &zeroize::Zeroizing::new(native))
        .map_err(|()| format!("the system's certificate list {NO_CERTIFICATE}"))?;
    for key in TRUST_KEYS {
        // Only daemon-inherited trust paths are authority to read a file.
        // Tool env values are replaced, not read on the caller's behalf.
        if let Some(path) = std::env::var_os(key).map(PathBuf::from) {
            let input = std::fs::read(path).map_err(|error| format!("{key}: {error}"))?;
            append_public_certificates(&mut pem, &zeroize::Zeroizing::new(input))
                .map_err(|()| format!("{key} {NO_CERTIFICATE}"))?;
        }
    }
    if let Some(directories) = std::env::var_os("SSL_CERT_DIR") {
        let failed = |error: std::io::Error| format!("SSL_CERT_DIR: {error}");
        for directory in std::env::split_paths(&directories) {
            for entry in std::fs::read_dir(directory).map_err(failed)? {
                let path = entry.map_err(failed)?.path();
                if path.is_file() {
                    let input = zeroize::Zeroizing::new(std::fs::read(path).map_err(failed)?);
                    let _ = append_public_certificates(&mut pem, &input);
                }
            }
        }
    }
    append_public_certificates(&mut pem, ca.as_bytes())
        .map_err(|()| format!("the proxy's own certificate list {NO_CERTIFICATE}"))?;
    crate::private_storage::write(path, pem).map_err(|error| format!("writing the list: {error}"))
}

fn append_public_certificates(output: &mut Vec<u8>, input: &[u8]) -> Result<(), ()> {
    use base64::Engine;
    use rustls::pki_types::pem::PemObject;
    let mut count = 0;
    for certificate in rustls::pki_types::CertificateDer::pem_slice_iter(input) {
        let certificate = certificate.map_err(|_| ())?;
        // Extracting a trust anchor validates certificate structure without
        // treating private-key blocks or arbitrary PEM text as public data.
        rustls::RootCertStore::empty()
            .add(certificate.clone())
            .map_err(|_| ())?;
        output.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        let encoded = base64::engine::general_purpose::STANDARD.encode(certificate.as_ref());
        for line in encoded.as_bytes().chunks(64) {
            output.extend_from_slice(line);
            output.push(b'\n');
        }
        output.extend_from_slice(b"-----END CERTIFICATE-----\n");
        count += 1;
    }
    if count == 0 {
        Err(())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn native_roots() -> Result<Vec<u8>, ()> {
    for path in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ] {
        if let Ok(pem) = std::fs::read(path) {
            if !pem.is_empty() {
                return Ok(pem);
            }
        }
    }
    Err(())
}

#[cfg(target_os = "macos")]
fn native_roots() -> Result<Vec<u8>, ()> {
    use security_framework::trust_settings::{Domain, TrustSettings, TrustSettingsForCertificate};
    let mut certificates = std::collections::BTreeMap::new();
    // Mirror rustls-native-certs 0.8.4/src/macos.rs:15-68: User overrides Admin
    // overrides System, including an explicit Deny of an otherwise trusted root.
    for domain in [Domain::User, Domain::Admin, Domain::System] {
        let settings = TrustSettings::new(domain);
        let Ok(iter) = settings.iter() else {
            continue;
        };
        for certificate in iter {
            let trust = settings
                .tls_trust_settings_for_certificate(&certificate)
                .map_err(|_| ())?
                .unwrap_or(TrustSettingsForCertificate::TrustRoot);
            certificates.entry(certificate.to_der()).or_insert(trust);
        }
    }
    macos_roots_pem(certificates)
}

#[cfg(target_os = "macos")]
fn macos_roots_pem(
    certificates: std::collections::BTreeMap<
        Vec<u8>,
        security_framework::trust_settings::TrustSettingsForCertificate,
    >,
) -> Result<Vec<u8>, ()> {
    use base64::Engine;
    use security_framework::trust_settings::TrustSettingsForCertificate::{TrustAsRoot, TrustRoot};
    let mut pem = Vec::new();
    for (der, trust) in certificates {
        if !matches!(trust, TrustRoot | TrustAsRoot) {
            continue;
        }
        pem.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        let encoded = base64::engine::general_purpose::STANDARD.encode(der);
        for line in encoded.as_bytes().chunks(64) {
            pem.extend_from_slice(line);
            pem.push(b'\n');
        }
        pem.extend_from_slice(b"-----END CERTIFICATE-----\n");
    }
    if pem.is_empty() {
        Err(())
    } else {
        Ok(pem)
    }
}

#[cfg(windows)]
fn native_roots() -> Result<Vec<u8>, ()> {
    crate::secret_proxy::windows_roots::pem()
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn native_roots() -> Result<Vec<u8>, ()> {
    Err(())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_HTTPS_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
    static TEST_VAULT: std::cell::RefCell<Option<Arc<dyn SecretVault>>> = const { std::cell::RefCell::new(None) };
    #[cfg(unix)]
    static TEST_UPSTREAM: std::cell::RefCell<Option<rustls::ClientConfig>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support {
    // The vault-swapping helper below is the only user on some platforms;
    // the rest of this module is Unix-only.
    #[cfg(any(unix, feature = "test-support"))]
    use super::*;

    #[cfg(unix)]
    pub fn set_https_port(port: Option<u16>) {
        TEST_HTTPS_PORT.with(|slot| slot.set(port));
    }

    // Only the test-support bridge swaps the vault; the production vault
    // reader above keeps the state alive in test builds.
    #[cfg(feature = "test-support")]
    pub fn replace_vault(vault: Option<Arc<dyn SecretVault>>) -> Option<Arc<dyn SecretVault>> {
        TEST_VAULT.with(|slot| slot.replace(vault))
    }

    #[cfg(target_os = "macos")]
    pub fn set_upstream(config: rustls::ClientConfig) {
        TEST_UPSTREAM.with(|slot| slot.replace(Some(config)));
    }

    #[cfg(unix)]
    pub fn unarmed_runtime(
        proxy: SecretProxy,
        bundle: PathBuf,
        lifetime: crate::secret::SecretScope,
        authorization: crate::secret::SecretScope,
    ) -> SharedRuntime {
        Arc::new(Mutex::new(Runtime {
            proxy,
            bundle,
            lifetime,
            authorization,
            armed: false,
            local: false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            continuation: Default::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            git_policy: None,
            schannel_git: false,
            ssh: None,
            ended_ssh_lines: Vec::new(),
            approval_waits: None,
            ssh_disconnect: Default::default(),
        }))
    }

    #[cfg(unix)]
    pub fn native_roots() -> Result<Vec<u8>, ()> {
        super::native_roots()
    }

    #[cfg(unix)]
    pub fn write_bundle(path: &Path, ca: &str) -> Result<(), String> {
        super::write_bundle(path, ca)
    }
}

#[cfg(all(test, unix))]
mod local_launch_tests {
    use super::*;

    #[test]
    fn local_ssh_disabled_or_ineligible_setup_leaves_plan_and_environment_unchanged() {
        let _call = local_call_scope(None);
        let root = tempfile::tempdir().unwrap();
        let task = super::super::persistence::allocate_task_layout(root.path(), "ssh-off").unwrap();
        let mut plan = SpawnPlan::Unsandboxed;
        let before = format!("{plan:?}");
        let env = HashMap::from([("SSH_AUTH_SOCK".into(), "user-socket".into())]);
        assert!(prepare_local(&mut plan, &task, "", &env, root.path())
            .unwrap()
            .is_none());
        assert_eq!(format!("{plan:?}"), before);
        assert_eq!(
            env,
            HashMap::from([("SSH_AUTH_SOCK".into(), "user-socket".into())])
        );
        assert!(std::fs::read_dir(&task.paths.control_dir)
            .unwrap()
            .next()
            .is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn local_proxy_bundle_excludes_explicitly_distrusted_macos_roots() {
        use rustls::pki_types::pem::PemObject;
        use security_framework::trust_settings::TrustSettingsForCertificate::{Deny, TrustRoot};
        let denied = rustls::pki_types::CertificateDer::from_pem_slice(include_bytes!(
            "../../../aft-net/src/secret_proxy/fixtures/server-auth-root.pem"
        ))
        .unwrap();
        let allowed = rustls::pki_types::CertificateDer::from_pem_slice(include_bytes!(
            "../../../aft-net/src/secret_proxy/fixtures/code-signing-root.pem"
        ))
        .unwrap();
        let mut certificates = std::collections::BTreeMap::new();
        // User-domain deny precedes the system-domain trust for the same root.
        certificates.entry(denied.to_vec()).or_insert(Deny);
        certificates.entry(denied.to_vec()).or_insert(TrustRoot);
        certificates.entry(allowed.to_vec()).or_insert(TrustRoot);
        let pem = macos_roots_pem(certificates).unwrap();
        let actual = rustls::pki_types::CertificateDer::pem_slice_iter(&pem)
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        assert_eq!(actual, vec![allowed]);
    }

    fn probe_plan(directory: &Path) -> SpawnPlan {
        use std::os::unix::fs::PermissionsExt;
        let launcher = directory.join("probe-launcher");
        std::fs::write(&launcher, format!("#!/bin/sh\ntest \"$1\" = sandbox-launch && test \"$2\" = --profile-json || exit 9\ncase \"$3\" in *'\"mode\":\"strict\"'*) ;; *) exit 10;; esac\nprintf profile > '{}'\nshift 3\ntest \"$1\" != --report-file || shift 2\ntest \"$1\" = -- || exit 11\nshift\nexec \"$@\"\n", directory.join("used-profile").display())).unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut plan = crate::local_secret::trusted_binary::readonly_test_plan(directory);
        if let SpawnPlan::Launcher { launcher_path, .. } = &mut plan {
            *launcher_path = launcher;
        }
        plan
    }

    fn fake_git(hang: bool) -> (tempfile::TempDir, HashMap<String, String>, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(std::env::current_exe().unwrap().parent().unwrap())
            .unwrap();
        let root = directory.path().canonicalize().unwrap();
        let bin = root.join("bin");
        let exec = root.join("custom libexec");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(&exec).unwrap();
        let marker = root.join("probe-count");
        let quote =
            |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
        let ending = if hang {
            "exec /bin/sleep 30".to_owned()
        } else {
            format!("printf '%s\\n' {}", quote(&exec))
        };
        std::fs::write(bin.join("git"), format!("#!/bin/sh\ntest \"$#\" -eq 1 && test \"$1\" = --exec-path && test -z \"${{HOME+x}}${{GIT_EXEC_PATH+x}}\" || exit 7\nprintf 'call\\n' >> {}\n{ending}\n", quote(&marker))).unwrap();
        std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let helper = exec.join("git-remote-https");
        std::fs::write(&helper, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        (
            directory,
            HashMap::from([("PATH".into(), bin.to_string_lossy().into_owned())]),
            exec,
            marker,
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_proxy_relaxed_profile_cannot_verify_a_git_credential_caller() {
        let (directory, env, _, marker) = fake_git(false);
        let mut plan = probe_plan(directory.path());
        if let SpawnPlan::Launcher { profile, .. } = &mut plan {
            profile.mode = crate::config::SandboxMode::Standard;
        }
        assert_eq!(
            resolve_remote_https(&plan, &env, directory.path()),
            Err(None)
        );
        assert!(!marker.exists());
        assert!(!git_caller_verifiable(&SpawnPlan::Unenforced {
            mode: crate::config::SandboxMode::Standard,
            worker_gh_fence: false,
        }));
        assert!(git_caller_verifiable(&SpawnPlan::Unsandboxed));
        assert!(git_caller_verifiable(&probe_plan(directory.path())));
    }

    #[test]
    fn local_proxy_git_exec_path_discovers_a_custom_trusted_installation_and_caches_it() {
        let (directory, env, exec, marker) = fake_git(false);
        std::os::unix::fs::symlink(
            "/bin/sh",
            PathBuf::from(&env["PATH"]).join("git-remote-https"),
        )
        .unwrap();
        let plan = probe_plan(directory.path());
        for _ in 0..2 {
            let (_, helper) = resolve_remote_https(&plan, &env, directory.path()).unwrap();
            assert_eq!(
                helper.path(),
                exec.join("git-remote-https").canonicalize().unwrap()
            );
        }
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "call\n",
            "one probe per Git file identity"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("used-profile")).unwrap(),
            "profile"
        );
    }

    #[test]
    fn local_proxy_refuses_untrusted_first_git_without_probing_or_selecting_a_path_helper() {
        let (directory, env, _, marker) = fake_git(false);
        std::os::unix::fs::symlink(
            std::env::current_exe().unwrap(),
            PathBuf::from(&env["PATH"]).join("git-remote-https"),
        )
        .unwrap();
        assert_eq!(
            resolve_remote_https(&SpawnPlan::Unsandboxed, &env, directory.path()),
            Err(Some(PathBuf::from(&env["PATH"]).join("git")))
        );
        assert!(!marker.exists(), "untrusted Git executed before refusal");
    }

    #[test]
    fn local_proxy_drops_relative_path_entries_before_selecting_git() {
        let (directory, mut env, _, _) = fake_git(false);
        let relative = directory.path().join("relative");
        std::fs::create_dir(&relative).unwrap();
        std::fs::write(relative.join("git"), b"#!/bin/sh\nexit 9\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(relative.join("git"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        env.insert("PATH".into(), format!("relative:{}", env["PATH"]));
        assert!(
            resolve_remote_https(&probe_plan(directory.path()), &env, directory.path()).is_ok()
        );
    }

    #[test]
    fn local_proxy_git_exec_path_hanging_probe_is_bounded_and_asked_again_later() {
        let (directory, env, exec, marker) = fake_git(true);
        let plan = probe_plan(directory.path());
        let path = PathBuf::from(env.get("PATH").unwrap()).join("git");
        let binary = crate::local_secret::trusted_binary::verify_path_for_plan(
            &path,
            unsafe { libc::geteuid() },
            &plan,
            crate::local_secret::refusal::Program::Git,
        )
        .unwrap();
        use crate::secret_proxy::git_exec::{exec_path_within, Limits};
        use std::time::{Duration, Instant};
        let limits = |retry_failure_after| Limits {
            probe: Duration::from_secs(2),
            retry_failure_after,
        };
        let later = limits(Duration::from_secs(3600));
        let start = Instant::now();
        assert!(exec_path_within(&binary, &plan, None, &later).is_none());
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "the 2s probe bound was not enforced"
        );
        assert!(exec_path_within(&binary, &plan, None, &later).is_none());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "call\n");

        // The same file answers now, as after a slow first start.
        let script = std::fs::read_to_string(&path).unwrap();
        let answer = format!("printf '%s\\n' '{}'", exec.display());
        std::fs::write(&path, script.replace("exec /bin/sleep 30", &answer)).unwrap();
        let now = limits(Duration::ZERO);
        assert_eq!(exec_path_within(&binary, &plan, None, &now), Some(exec));
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "call\ncall\n");
        drop(directory);
    }

    /// Commands with a placeholder and commands with a saved Git login both use a
    /// proxy of AFT's, and the company's must not take its place.
    #[test]
    fn a_command_with_a_saved_key_gets_afts_own_proxy_and_not_the_companys() {
        const NAME: &str = "bash_background::secrets::local_launch_tests::a_command_with_a_saved_key_gets_afts_own_proxy_and_not_the_companys";
        if !aft_base::test_proxy::alone(NAME) {
            return;
        }
        aft_base::platform_tls::install_default_provider();
        let company = "http://proxy.test:8080";
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let scope = crate::secret::SecretScope::from_stamp(
            &serde_json::from_value(serde_json::json!({
                "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                "owner_authorized":true,"kind":"head","ref":"company-proxy","scope_epoch":1
            }))
            .unwrap(),
        );
        let config = ProxyConfig::new(
            Arc::new(UnavailableVault),
            scope.clone(),
            scope.clone(),
            vec!["test".into()],
            None,
            None,
            "company-proxy".into(),
        );
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let runtime = Arc::new(Mutex::new(Runtime {
            proxy: SecretProxy::start_for_test(config, tls).unwrap(),
            bundle: root.join("bundle.pem"),
            lifetime: scope.clone(),
            authorization: scope,
            armed: false,
            local: false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            continuation: Default::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            git_policy: None,
            schannel_git: false,
            ssh: None,
            ended_ssh_lines: Vec::new(),
            approval_waits: None,
            ssh_disconnect: Default::default(),
        }));
        let own = runtime.lock().unwrap().proxy.proxy_url().to_string();
        // First the proxy from the computer's settings, then the one from variables.
        let proxy = || {
            Some(aft_base::system_proxy::ProxyForCommands {
                address: company.into(),
                in_local_network: false,
            })
        };
        aft_base::system_proxy::set_for_test(Some(aft_base::system_proxy::SystemProxies {
            http: proxy(),
            https: proxy(),
            exceptions: company.into(),
        }));
        for from_variables in [false, true] {
            if from_variables {
                for key in PROXY_KEYS.iter().chain(&REMOVE_KEYS) {
                    std::env::set_var(key, company);
                }
            }
            let task =
                super::super::persistence::allocate_task_layout(&root, "company-proxy").unwrap();
            let request = HashMap::new();
            let policy = SpawnPlan::Unenforced {
                mode: crate::config::SandboxMode::Credentials,
                worker_gh_fence: false,
            };
            let environment =
                crate::sandbox_spawn::approved_environment_for_plan(&policy, &request);
            let prepared = crate::sandbox_spawn::prepare_task_payload(
                &task,
                b"true",
                &root,
                &root,
                &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                Path::new("/bin/sh"),
                &environment,
            )
            .unwrap();
            let plan = policy.with_prepared_task(prepared);
            let values = |expected: [Option<&str>; 2]| {
                let mut command = std::process::Command::new("true");
                crate::sandbox_spawn::apply_sandbox_environment(&plan, &mut command, &request);
                for (keys, expected) in [PROXY_KEYS, REMOVE_KEYS].into_iter().zip(expected) {
                    for key in keys {
                        let value = command.get_envs().find(|(name, _)| *name == key);
                        let value = value.and_then(|(_, value)| value?.to_str());
                        assert_eq!(value, expected, "{key}");
                    }
                }
            };
            if from_variables {
                values([Some(company), Some(company)]);
            } else {
                for key in PROXY_KEYS.iter().chain(&["NO_PROXY", "no_proxy"]) {
                    let value = environment.get(std::ffi::OsStr::new(key));
                    assert_eq!(value, Some(&company.into()), "{key}");
                }
            }
            runtime.lock().unwrap().local = false;
            plan.prepared_task()
                .unwrap()
                .set_secret_runtime(runtime.clone());
            values([Some(&own), None]);
            runtime.lock().unwrap().local = true;
            values([None, None]);
        }
    }

    #[test]
    fn local_proxy_bundle_and_native_host_off_plans_keep_signer_private() {
        use rustls::pki_types::pem::PemObject as _;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let stamp = serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "owner_authorized":true,"kind":"head","ref":"local-launch","scope_epoch":1
        }))
        .unwrap();
        let scope = crate::secret::SecretScope::from_stamp(&stamp);
        let call = crate::local_secret::eligibility::EligibleCall {
            scopes: crate::secret::eligibility::CallScopes {
                authorization: scope.clone(),
                lifetime: scope,
            },
            form: crate::secret::eligibility::EligibilityForm::DirectHead,
            upstream_ssh_auth_sock: None,
        };
        let _call = local_call_scope(Some(call));
        for tier in ["off", "host", "native"] {
            let native = tier == "native";
            let task =
                super::super::persistence::allocate_task_layout(&root, "local-proxy").unwrap();
            let environment =
                crate::sandbox_spawn::approved_payload_environment(&HashMap::new(), &root);
            let prepared = crate::sandbox_spawn::prepare_task_payload(
                &task,
                b"true",
                &root,
                &root,
                &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                Path::new("/bin/sh"),
                &environment,
            )
            .unwrap();
            let policy = if native {
                let profile = serde_json::from_value(serde_json::json!({
                    "v":crate::sandbox_profile::SANDBOX_PROFILE_VERSION, "mode":"strict", "worker_jail":false,
                    "data_policy":{"deny":[],"read_allow":[],"write_allow":[]},
                    "writable_roots":[],"write_deny":[],"write_deny_nested":[],
                    "read_allow":[],"read_deny":[],"socket_deny":[],"cache_roots":[],"temp_dir":root,
                })).unwrap();
                SpawnPlan::launcher_for_test(profile, PathBuf::from("/aft"))
            } else if tier == "host" {
                SpawnPlan::Host {
                    shell_path: PathBuf::from("/bin/sh"),
                    environment: environment.clone(),
                }
            } else {
                SpawnPlan::Unsandboxed
            };
            let mut plan = policy.with_prepared_task(prepared);
            let runtime = prepare_local(&mut plan, &task, "", &HashMap::new(), &root)
                .unwrap()
                .unwrap();
            let runtime = runtime.lock().unwrap();
            assert!(std::fs::metadata(&runtime.bundle)
                .unwrap()
                .permissions()
                .readonly());
            let bundle = std::fs::read(&runtime.bundle).unwrap();
            let certificates = rustls::pki_types::CertificateDer::pem_slice_iter(&bundle)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let proxy = runtime.proxy.ca_pem();
            let proxy = rustls::pki_types::CertificateDer::pem_slice_iter(proxy.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            assert!(certificates.iter().any(|certificate| certificate != &proxy));
            assert_eq!(certificates.last(), Some(&proxy));
            let env = runtime
                .exec_environment_with(&HashMap::new())
                .into_iter()
                .collect::<HashMap<_, _>>();
            assert_eq!(env["GIT_CONFIG_COUNT"], "5");
            assert_eq!(env["GIT_CONFIG_VALUE_1"], runtime.bundle.to_string_lossy());
            assert_eq!(env["GIT_CONFIG_VALUE_2"], "");
            assert_eq!(env["GIT_CONFIG_KEY_4"], "http.proxyAuthMethod");
            assert_eq!(env["GIT_CONFIG_VALUE_4"], "basic");
            assert!(!env.contains_key("GIT_ASKPASS"));
            assert!(!env.contains_key("HTTPS_PROXY"));
            // All files in the call-visible control directory contain only
            // payload/public data: no CA private key or proxy URL is serialized.
            for file in std::fs::read_dir(&task.paths.control_dir).unwrap() {
                let file = file.unwrap();
                if file.file_type().unwrap().is_file() {
                    let bytes = std::fs::read(file.path()).unwrap();
                    assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE KEY"));
                    assert!(!bytes
                        .windows(env["GIT_CONFIG_VALUE_0"].len())
                        .any(|bytes| bytes == env["GIT_CONFIG_VALUE_0"].as_bytes()));
                }
            }
            if native {
                let profile = plan
                    .changed_files_read_profile()
                    .expect("native policy lost");
                assert!(profile.secret_proxy);
                assert!(profile.read_allow.contains(&runtime.bundle));
                assert!(profile.data_policy.read_allow.contains(&runtime.bundle));
                assert!(profile.write_deny_nested.contains(&runtime.bundle));
            } else {
                assert!(plan.changed_files_read_profile().is_none());
            }
        }
    }
}

#[cfg(test)]
mod git_for_windows_tests {
    use super::*;

    #[test]
    fn only_git_for_windows_gets_the_windows_tls_backend() {
        let programs = Path::new("Program Files");
        for (helper, expected) in [
            ("Git/mingw64/libexec/git-core/git-remote-https.exe", true),
            ("Git/clangarm64/libexec/git-core/git-remote-https.exe", true),
            ("Git/MINGW32/libexec/git-core/git-remote-https.exe", true),
            ("cygwin64/usr/libexec/git-core/git-remote-https.exe", false),
            ("cygwin64/lib/git-core/git-remote-https.exe", false),
        ] {
            let path = programs.join(helper);
            assert_eq!(is_git_for_windows_helper(&path), expected, "{helper}");
        }
    }
}
