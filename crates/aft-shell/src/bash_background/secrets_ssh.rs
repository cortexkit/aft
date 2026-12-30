//! The task runtime owns both the listener and its deferred, session-bound agent.

use super::{git_trust_plan, GIT_CONTEXT};
use crate::local_secret::{
    approval,
    caller::CallSession,
    helper,
    known_hosts::KnownHosts,
    refusal::{Program, Refusal},
    ssh_agent::{self, Backend, BackendFuture, Delivery, Identity, Login},
    ssh_sources::{SocketAgent, Sources, UnavailableEnrolledKeys},
    trusted_binary,
};
use crate::local_secret::{ssh_host_failure::HostFailure, ssh_key_copies, ssh_starter::Starter};
use crate::sandbox_spawn::SpawnPlan;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

pub(super) struct Runtime {
    listener: helper::Listener,
    handler: Arc<Mutex<Option<helper::Handler>>>,
    backend: Arc<CallBackend>,
    plan: SpawnPlan,
    environment: HashMap<String, String>,
    home: PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    upstream: Option<PathBuf>,
    known_hosts: Arc<KnownHosts>,
    ssh: Option<trusted_binary::TrustedBinary>,
    starter: Option<Arc<Starter>>,
    host_failure: HostFailure,
    #[cfg(windows)]
    paths: super::super::persistence::TaskPaths,
    #[cfg(all(unix, any(test, feature = "test-support")))]
    test_login: Option<Login>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "secrets_ssh_recovery.rs"]
mod recovery;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(in crate::bash_background) use recovery::RecoveryPolicy;

struct CallBackend {
    sources: Option<Sources>,
    refusals: Arc<Mutex<crate::local_secret::refusal::RefusalLines>>,
}

impl Backend for CallBackend {
    fn identities<'a>(&'a self, login: &'a Login) -> BackendFuture<'a, Vec<Identity>> {
        Box::pin(async move {
            self.sources
                .as_ref()
                .ok_or(Refusal::SecretApprovalUnavailable)?
                .identities(login)
                .await
        })
    }

    fn sign<'a>(
        &'a self,
        login: &'a Login,
        key: &'a [u8],
        data: &'a [u8],
        flags: u32,
        deliver: &'a mut Delivery<'_>,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            self.sources
                .as_ref()
                .ok_or(Refusal::SecretApprovalUnavailable)?
                .sign(login, key, data, flags, deliver)
                .await
        })
    }

    fn refused(&self, refusal: Refusal<'_>) {
        #[cfg(test)]
        eprintln!("ssh request refused: {refusal:?}");
        self.refusals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(refusal);
    }
}

impl Runtime {
    pub(super) fn prepare(
        plan: &mut SpawnPlan,
        call: &crate::local_secret::eligibility::EligibleCall,
        command: &str,
        environment: &HashMap<String, String>,
        workdir: &Path,
        paths: &super::super::persistence::TaskPaths,
    ) -> Result<Self, ()> {
        let refusals = Arc::new(Mutex::new(crate::local_secret::refusal::RefusalLines::new()));
        let sink = refusals.clone();
        let sources = GIT_CONTEXT
            .with(|slot| slot.borrow().clone())
            .and_then(|(context, db)| {
                let (consent, lost) = approval::production_consent(&context).ok()?;
                Sources::new(
                    context,
                    call.scopes.lifetime.stamp(),
                    db,
                    consent,
                    Arc::new(crate::secret::transport::for_current_command()?),
                    Arc::new(SocketAgent(
                        call.upstream_ssh_auth_sock.as_ref().map(PathBuf::from),
                    )),
                    Arc::new(UnavailableEnrolledKeys),
                    lost,
                    Arc::new(move |refusal| {
                        sink.lock().unwrap_or_else(|p| p.into_inner()).push(refusal)
                    }),
                )
                .ok()
            });
        #[cfg(all(unix, any(test, feature = "test-support")))]
        let sources = TEST_SETUP
            .with(|slot| slot.borrow().clone())
            .map_or(sources, |setup| {
                GIT_CONTEXT
                    .with(|slot| slot.borrow().clone())
                    .and_then(|(context, db)| {
                        Sources::new(
                            context,
                            call.scopes.lifetime.stamp(),
                            db,
                            setup.consent,
                            setup.vault,
                            Arc::new(SocketAgent(
                                call.upstream_ssh_auth_sock.as_ref().map(PathBuf::from),
                            )),
                            Arc::new(UnavailableEnrolledKeys),
                            setup.lost,
                            Arc::new(|_| {}),
                        )
                        .ok()
                    })
            });
        #[cfg(all(windows, any(test, feature = "test-support")))]
        let sources = super::test_sources::current()
            .and_then(|setup| {
                let (context, db) = GIT_CONTEXT.with(|slot| slot.borrow().clone())?;
                Sources::new(
                    context,
                    call.scopes.lifetime.stamp(),
                    db,
                    setup.consent,
                    setup.vault,
                    Arc::new(SocketAgent(
                        call.upstream_ssh_auth_sock.as_ref().map(PathBuf::from),
                    )),
                    Arc::new(UnavailableEnrolledKeys),
                    setup.lost,
                    Arc::new(|_| {}),
                )
                .ok()
            })
            .or(sources);
        let backend = Arc::new(CallBackend { sources, refusals });
        let handler = Arc::new(Mutex::new(None::<helper::Handler>));
        let slot = handler.clone();
        // Only a sandboxed command needs the extra access entry; without the
        // sandbox its token is the user's own.
        #[cfg(windows)]
        let capability = matches!(plan, SpawnPlan::Launcher { .. })
            .then(crate::local_secret::windows_job::CallCapability::generate)
            .transpose()
            .map_err(|_| ())?
            .map(Arc::new);
        let listener = helper::Listener::bind_local(
            Program::Ssh,
            Arc::new(|_, _| Ok(())),
            Arc::new(move |connection| {
                let handler = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
                Box::pin(async move {
                    handler.ok_or(Refusal::SecretApprovalUnavailable)?(connection).await
                })
            }),
            #[cfg(windows)]
            capability,
        )
        .map_err(|error| {
            #[cfg(test)]
            eprintln!("ssh listener setup failed: {error}");
            #[cfg(not(test))]
            let _ = error;
        })?;
        plan.enable_local_secret_helper(&listener)?;
        let trust_plan = git_trust_plan(plan);
        let path = environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| std::ffi::OsString::from(value))
            .unwrap_or_else(|| crate::effective_path::effective_path().to_os_string());
        #[cfg(windows)]
        let path = crate::sandbox_spawn::isolated_environment_for_plan(plan, environment)
            .and_then(|env| {
                env.into_iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            })
            .map_or(path, |(_, path)| path);
        let trusted = |name: &str| {
            trusted_binary::resolve_for_plan(
                std::ffi::OsStr::new(name),
                &path,
                workdir,
                invoking_uid(),
                &trust_plan,
                Program::Ssh,
            )
            .ok()
        };
        #[cfg(unix)]
        let ssh = trusted("ssh");
        #[cfg(windows)]
        let ssh = preferred_windows_ssh(&trust_plan, || trusted("ssh.exe"));
        let home = crate::environment::non_empty_os_var("HOME")
            .or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        // The command doesn't run yet, so it can't have changed these files.
        let known_hosts = Arc::new(KnownHosts::read(&home, &trust_plan));
        let mut runtime = Self {
            listener,
            handler,
            backend,
            plan: trust_plan.clone(),
            environment: environment.clone(),
            home,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            upstream: call.upstream_ssh_auth_sock.as_ref().map(PathBuf::from),
            known_hosts,
            ssh,
            starter: None,
            host_failure: HostFailure::in_output_of(paths.clone()),
            #[cfg(windows)]
            paths: paths.clone(),
            #[cfg(all(unix, any(test, feature = "test-support")))]
            test_login: None,
        };
        let keys = ssh_key_copies::named_in(command, &runtime.home, &trust_plan);
        #[cfg(all(unix, any(test, feature = "test-support")))]
        let mut keys = keys;
        #[cfg(all(unix, any(test, feature = "test-support")))]
        TEST_SETUP.with(|slot| {
            if let Some(setup) = slot.borrow().as_ref() {
                runtime.home = setup.home.clone();
                let plan = setup.known_hosts_plan.as_ref().unwrap_or(&runtime.plan);
                runtime.known_hosts = Arc::new(KnownHosts::read(&setup.home, plan));
                keys = ssh_key_copies::named_in(command, &setup.home, plan);
                if let Some((image, login)) = &setup.client {
                    runtime.ssh = Some(image.clone());
                    runtime.plan =
                        trusted_binary::readonly_test_plan(image.path().parent().unwrap());
                    runtime.test_login = Some(login.clone());
                }
            }
        });
        #[cfg(unix)]
        if let (Some(ssh), Some(temp), true) = (
            &runtime.ssh,
            plan.temp_dir(),
            plan.local_secret_closes_ssh_folder(),
        ) {
            // scp and sftp start the ssh of their own installation. The agent
            // accepts it only if it is the ssh that AFT verified.
            let copying = ["scp", "sftp"]
                .into_iter()
                .filter_map(|name| Some((name, trusted(name)?)))
                .filter(|(_, program)| program.path().parent() == ssh.path().parent())
                .collect::<Vec<_>>();
            runtime.starter = Starter::write(
                &paths.control_dir,
                temp,
                &runtime.known_hosts,
                ssh,
                &copying,
                &keys,
            )
            .map(Arc::new);
            if let Some(starter) = &runtime.starter {
                plan.enable_local_secret_files(starter.files())?;
            }
        }
        #[cfg(windows)]
        if let (Some(ssh), true) = (&runtime.ssh, plan.local_secret_closes_ssh_folder()) {
            if let Ok(launcher) = crate::sandbox_spawn::windows_mxc::launcher_path() {
                let copying = ["scp", "sftp"]
                    .into_iter()
                    .filter_map(|name| {
                        let candidate = ssh.path().with_file_name(format!("{name}.exe"));
                        let binary = trusted_binary::verify_path_for_plan(
                            &candidate,
                            0,
                            &trust_plan,
                            Program::Ssh,
                        )
                        .ok()?;
                        (binary.path().parent() == ssh.path().parent()).then_some((name, binary))
                    })
                    .collect::<Vec<_>>();
                let temp = crate::sandbox_spawn::windows_mxc::task_temp_path(paths);
                runtime.starter = Starter::write(
                    &paths.control_dir,
                    &temp,
                    &runtime.known_hosts,
                    ssh,
                    &copying,
                    &keys,
                    &launcher,
                )
                .map(Arc::new);
                if let Some(starter) = &runtime.starter {
                    plan.enable_local_secret_files(starter.grants())?;
                    runtime.plan = git_trust_plan(plan);
                }
            }
        }
        Ok(runtime)
    }

    pub(super) fn arm(&self, session: CallSession) -> Result<(), ()> {
        static VERSIONS: OnceLock<Arc<ssh_agent::VersionCache>> = OnceLock::new();
        let agent = ssh_agent::Agent::new(
            ssh_agent::CallPolicy {
                session: session.clone(),
                ssh: self.ssh.clone(),
                plan: self.plan.clone(),
                environment: self.environment.clone(),
                home: self.home.clone(),
                known_hosts: self.known_hosts.clone(),
                starter: self.starter.clone(),
                invoking_uid: invoking_uid(),
                #[cfg(windows)]
                paths: self.paths.clone(),
            },
            self.backend.clone(),
            VERSIONS.get_or_init(Default::default).clone(),
        );
        #[cfg(all(unix, any(test, feature = "test-support")))]
        let agent = if let Some(login) = &self.test_login {
            agent.with_test_login(login.clone())
        } else {
            agent
        };
        *self.handler.lock().unwrap_or_else(|p| p.into_inner()) = Some(agent.handler());
        self.listener.arm(session).map_err(|error| {
            #[cfg(test)]
            eprintln!("ssh listener arm failed: {error:?}");
            #[cfg(not(test))]
            let _ = error;
        })
    }

    #[cfg(windows)]
    pub(super) fn capability(
        &self,
    ) -> Option<Arc<crate::local_secret::windows_job::CallCapability>> {
        self.listener.capability()
    }

    #[cfg(windows)]
    pub(super) fn client(&self) -> Option<super::windows_ssh::SshClient> {
        if let Some(starter) = &self.starter {
            return super::windows_ssh::SshClient::for_starter(&starter.executable());
        }
        super::windows_ssh::SshClient::new(self.ssh.as_ref()?.path())
    }

    /// The command's `PATH` with this call's starter first. Add it to the environment
    /// that the command really gets: an earlier `PATH` can still change.
    #[cfg(unix)]
    pub(super) fn path_with_starter(&self, path: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
        self.starter.as_ref()?.first_on(path)
    }

    /// The launcher's end of the channel on which this call's agent learns who
    /// connects to it where bubblewrap is missing.
    #[cfg(target_os = "linux")]
    pub(super) fn agent_channel(&self) -> Option<std::os::fd::OwnedFd> {
        self.listener.launchers_end()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn listener(&self) -> &helper::Listener {
        &self.listener
    }

    pub(super) fn inject_environment(&self, env: &mut HashMap<String, String>) {
        self.listener.inject_agent_environment(env);
    }

    #[cfg(any(all(test, unix), all(windows, any(test, feature = "test-support"))))]
    pub(super) fn endpoint(&self) -> &Path {
        self.listener.endpoint()
    }

    pub(super) fn status(&self) -> Vec<String> {
        let refusals = self
            .backend
            .refusals
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut lines = refusals.lines().to_vec();
        if !refusals.say_unknown_server() && self.ssh_refused_server() {
            lines.push(Refusal::SshHostUnknown { host: None }.render());
        }
        lines
    }

    /// Whether an ssh with the copy of the known servers refused its server, so that it
    /// never asked AFT's agent.
    fn ssh_refused_server(&self) -> bool {
        self.starter
            .as_ref()
            .is_some_and(|starter| self.host_failure.printed(|| starter.one_missed_agent()))
    }

    pub(super) fn stop(&self) {
        self.listener.revoke();
        if let Some(starter) = &self.starter {
            starter.remove();
        }
        self.handler
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    }
}

#[cfg(windows)]
fn preferred_windows_ssh(
    plan: &SpawnPlan,
    from_path: impl FnOnce() -> Option<trusted_binary::TrustedBinary>,
) -> Option<trusted_binary::TrustedBinary> {
    if let Some(system) = crate::environment::non_empty_os_var("SystemRoot")
        .filter(|_| plan.local_secret_closes_ssh_folder())
        .map(|root| PathBuf::from(root).join("System32/OpenSSH/ssh.exe"))
    {
        // Git for Windows's bundled ssh cannot open the Windows agent pipe. Prefer the native
        // client even if Git's folders would have come first. A trust refusal
        // is not the same as a missing installation.
        match std::fs::symlink_metadata(&system) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return trusted_binary::verify_path_for_plan(&system, 0, plan, Program::Ssh).ok(),
        }
    }
    from_path()
}

#[cfg(all(unix, any(test, feature = "test-support")))]
#[derive(Clone)]
pub struct TestSetup {
    pub consent: Arc<dyn approval::Consent>,
    pub vault: Arc<dyn crate::secret::vault::SecretUseTransport>,
    pub lost: tokio::sync::watch::Receiver<bool>,
    pub home: PathBuf,
    /// Decides which known-hosts files count, instead of the call's own plan.
    pub known_hosts_plan: Option<SpawnPlan>,
    /// A program that plays ssh, and its login. Without it, the call uses the real
    /// ssh as in production.
    pub client: Option<(trusted_binary::TrustedBinary, Login)>,
}

#[cfg(all(unix, any(test, feature = "test-support")))]
thread_local! {
    static TEST_SETUP: std::cell::RefCell<Option<TestSetup>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(unix, any(test, feature = "test-support")))]
pub fn with_test_setup<R>(setup: TestSetup, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<TestSetup>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SETUP.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(TEST_SETUP.with(|slot| slot.replace(Some(setup))));
    run()
}

fn invoking_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}
