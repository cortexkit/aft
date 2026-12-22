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
    known_hosts: Arc<KnownHosts>,
    ssh: Option<trusted_binary::TrustedBinary>,
    #[cfg(windows)]
    paths: super::super::persistence::TaskPaths,
    #[cfg(all(unix, any(test, feature = "test-support")))]
    test_login: Option<Login>,
}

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
        environment: &HashMap<String, String>,
        workdir: &Path,
        #[cfg(windows)] paths: &super::super::persistence::TaskPaths,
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
        let sources = super::windows_test_support::current()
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
        let plan = git_trust_plan(plan);
        let path = environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| std::ffi::OsString::from(value))
            .unwrap_or_else(|| crate::effective_path::effective_path().to_os_string());
        let ssh = trusted_binary::resolve_for_plan(
            std::ffi::OsStr::new(if cfg!(windows) { "ssh.exe" } else { "ssh" }),
            &path,
            workdir,
            invoking_uid(),
            &plan,
            Program::Ssh,
        )
        .ok();
        let home = crate::environment::non_empty_os_var("HOME")
            .or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        // The command doesn't run yet, so it can't have changed these files.
        let known_hosts = Arc::new(KnownHosts::read(&home, &plan));
        let runtime = Self {
            listener,
            handler,
            backend,
            plan,
            environment: environment.clone(),
            home,
            known_hosts,
            ssh,
            #[cfg(windows)]
            paths: paths.clone(),
            #[cfg(all(unix, any(test, feature = "test-support")))]
            test_login: None,
        };
        #[cfg(all(unix, any(test, feature = "test-support")))]
        let mut runtime = runtime;
        #[cfg(all(unix, any(test, feature = "test-support")))]
        TEST_SETUP.with(|slot| {
            if let Some(setup) = slot.borrow().as_ref() {
                runtime.ssh = Some(setup.image.clone());
                runtime.home = setup.home.clone();
                let plan = setup.known_hosts_plan.as_ref().unwrap_or(&runtime.plan);
                runtime.known_hosts = Arc::new(KnownHosts::read(&setup.home, plan));
                runtime.plan =
                    trusted_binary::readonly_test_plan(setup.image.path().parent().unwrap());
                runtime.test_login = Some(setup.login.clone());
            }
        });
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
        super::windows_ssh::SshClient::new(self.ssh.as_ref()?.path())
    }

    pub(super) fn inject_environment(&self, env: &mut HashMap<String, String>) {
        self.listener.inject_agent_environment(env);
    }

    #[cfg(any(all(test, unix), all(windows, any(test, feature = "test-support"))))]
    pub(super) fn endpoint(&self) -> &Path {
        self.listener.endpoint()
    }

    pub(super) fn status(&self) -> Vec<String> {
        self.backend
            .refusals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .lines()
            .to_vec()
    }

    pub(super) fn stop(&self) {
        self.listener.revoke();
        self.handler
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    }
}

#[cfg(all(unix, any(test, feature = "test-support")))]
#[derive(Clone)]
pub struct TestSetup {
    pub consent: Arc<dyn approval::Consent>,
    pub vault: Arc<dyn crate::secret::vault::SecretUseTransport>,
    pub lost: tokio::sync::watch::Receiver<bool>,
    pub image: trusted_binary::TrustedBinary,
    pub home: PathBuf,
    /// Decides which known-hosts files count, instead of the call's own plan.
    pub known_hosts_plan: Option<SpawnPlan>,
    pub login: Login,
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
