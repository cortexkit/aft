use super::{ssh, ProxyConfig, Runtime, SecretProxy, SharedRuntime, GIT_CONTEXT};
use crate::bash_background::persistence::ResolvedTask;
use crate::bash_background::secret_handover::{self, Custody, LocalPolicy, Policy};
use crate::local_secret::caller::{CallSession, ProcessIdentity};
use crate::local_secret::cards::CardDb;
use crate::local_secret::output_reader::handover::Material;
use crate::local_secret::refusal::Program;
use crate::local_secret::scrub::ReaderProcess;
use crate::secret::{SecretScope, SubcSecretVault};
use std::io;
use std::sync::{Arc, Mutex};

impl Runtime {
    pub(in crate::bash_background) fn install_handover(
        &mut self,
        storage: &std::path::Path,
        task: &ResolvedTask,
        reader: &ReaderProcess,
        pid: u32,
        generation: u64,
    ) -> io::Result<secret_handover::Authority> {
        if !self.armed {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let leader = ProcessIdentity::of_pid(pid, Program::Ssh).map_err(|_| invalid())?;
        let (labels, ports, consent) = self.proxy.dispatch_policy();
        let policy = Policy {
            authorization: self.authorization.stamp().clone(),
            lifetime: self.lifetime.stamp().clone(),
            labels: labels.to_vec(),
            forbidden_loopback_ports: ports.to_vec(),
            consent_context: consent.cloned(),
            bundle: self.bundle.clone(),
            local: if self.local {
                Some(
                    GIT_CONTEXT
                        .with(|slot| {
                            let slot = slot.borrow();
                            let (context, _) = slot.as_ref()?;
                            Some(LocalPolicy {
                                project: context.project_root.clone(),
                                session: context.session.clone(),
                                git: self.git_policy.clone(),
                                ssh: self.ssh.as_ref()?.recovery_policy()?,
                            })
                        })
                        .ok_or_else(invalid)?,
                )
            } else {
                None
            },
        };
        let (listener, bytes) = self.proxy.export_setup().map_err(|_| invalid())?;
        let mut descriptors = vec![listener.into()];
        if let Some(ssh) = &self.ssh {
            descriptors.extend(ssh.retain_for_reader(reader.id())?);
        }
        let material = Material { bytes, descriptors };
        let agent_directory = self.ssh.as_ref().and_then(ssh::Runtime::agent_directory);
        let authority = policy.authority();
        let (held, continuity) = secret_handover::install(
            storage,
            task,
            reader,
            leader,
            policy,
            material,
            agent_directory,
            generation,
        )?;
        self.continuation = Custody::Held(held);
        if self.proxy.set_continuity(continuity).is_err() {
            self.continuation.stop();
            return Err(invalid());
        }
        Ok(authority)
    }

    pub(in crate::bash_background) fn detach_for_restart(&mut self) {
        if !matches!(self.continuation, Custody::Held(_)) {
            self.stop();
            return;
        }
        // The listener's copy at the reader keeps accepting suspended. The
        // current AFT's individual connections and approval waits end here.
        self.proxy.stop();
        if let Some(ssh) = &self.ssh {
            ssh.detach_for_reader();
        }
        self.continuation.detach();
    }

    pub(in crate::bash_background) fn recover(
        storage: &std::path::Path,
        task: &ResolvedTask,
        leader: ProcessIdentity,
        database: Option<CardDb>,
        policy_allowed: impl FnOnce(&Policy) -> bool,
        shutting_down: impl Fn() -> bool,
        generation: u64,
    ) -> io::Result<SharedRuntime> {
        let (policy, material, lease, journal, alias, uses) =
            secret_handover::take(storage, task, leader, &shutting_down, policy_allowed)?;
        let continuity = aft_net::secret_proxy::Continuity::new(journal.clone(), uses);
        let result = (|| {
            if policy.local.is_some() != policy.labels.is_empty() {
                return Err(invalid());
            }
            let mut descriptors = material.descriptors;
            if descriptors.is_empty() {
                return Err(invalid());
            }
            let listener = descriptors.remove(0).into();
            let session = policy
                .local
                .as_ref()
                .map(|local| local.session.as_str())
                .or_else(|| {
                    policy
                        .consent_context
                        .as_ref()
                        .map(|(_, session)| session.as_str())
                })
                .ok_or_else(invalid)?;
            let transport = recovered_transport(session)?;
            let authorization = SecretScope::from_stamp(&policy.authorization);
            let lifetime = SecretScope::from_stamp(&policy.lifetime);
            let ssh_disconnect =
                Arc::new(crate::bash_background::ssh_disconnect::Observation::default());
            let paths = task.paths.clone();
            let observation = ssh_disconnect.clone();
            let waits = aft_net::local_secret::approval_wait::ApprovalWaits::observing_ssh_filings(
                move || observation.filed(&paths),
            );
            let local_parts = policy
                .local
                .map(|local| {
                    restored_local(
                        task,
                        leader,
                        local,
                        descriptors,
                        &authorization,
                        &lifetime,
                        &waits,
                        database,
                        transport.clone(),
                    )
                })
                .transpose()?;
            let (ssh, delivery, git_policy) = match local_parts {
                Some((ssh, delivery, git)) => (Some(ssh), Some(delivery), git),
                None => (None, None, None),
            };
            let local = delivery.is_some();
            #[cfg(any(test, feature = "test-support"))]
            let fixture = super::test_sources::current().and_then(|sources| sources.https);
            #[cfg(any(test, feature = "test-support"))]
            let port = fixture.as_ref().map(|fixture| fixture.address.port());
            #[cfg(not(any(test, feature = "test-support")))]
            let port = None;
            let mut config = ProxyConfig::new(
                Arc::new(SubcSecretVault::new(transport)),
                authorization.clone(),
                lifetime.clone(),
                policy.labels,
                policy.consent_context,
                port,
                task.paths.task_id.clone(),
            );
            config.forbidden_loopback_ports = policy.forbidden_loopback_ports;
            let proxy = {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(fixture) = fixture {
                    SecretProxy::restore_setup_for_test(
                        config,
                        delivery,
                        leader,
                        listener,
                        &material.bytes,
                        continuity,
                        fixture.tls,
                    )
                    .inspect(|proxy| {
                        proxy.test_upstream(&fixture.host, fixture.address);
                    })
                } else {
                    SecretProxy::restore_setup(
                        config,
                        delivery,
                        leader,
                        listener,
                        &material.bytes,
                        continuity,
                    )
                }
                #[cfg(not(any(test, feature = "test-support")))]
                SecretProxy::restore_setup(
                    config,
                    delivery,
                    leader,
                    listener,
                    &material.bytes,
                    continuity,
                )
            }
            .map_err(|_| invalid())?;
            Ok(Self {
                proxy,
                bundle: policy.bundle,
                lifetime,
                authorization,
                armed: true,
                local,
                schannel_git: false,
                ssh,
                ended_ssh_lines: Vec::new(),
                approval_waits: local.then_some(waits),
                ssh_disconnect,
                continuation: Custody::Ordinary,
                git_policy,
            })
        })();
        let mut runtime = match result {
            Ok(runtime) => runtime,
            Err(error) => {
                if !shutting_down() {
                    lease.stop();
                }
                return Err(error);
            }
        };
        if shutting_down() {
            runtime.proxy.stop();
            if let Some(ssh) = &runtime.ssh {
                ssh.detach_for_reader();
            }
            runtime.continuation = Custody::Detached;
            return Err(io::ErrorKind::Interrupted.into());
        }
        runtime.continuation = Custody::Held(secret_handover::Held::new(
            generation, lease, journal, alias,
        )?);
        Ok(Arc::new(Mutex::new(runtime)))
    }
}

fn restored_local(
    task: &ResolvedTask,
    leader: ProcessIdentity,
    local: LocalPolicy,
    descriptors: Vec<std::os::fd::OwnedFd>,
    authorization: &SecretScope,
    lifetime: &SecretScope,
    waits: &aft_net::local_secret::approval_wait::ApprovalWaits,
    db: Option<CardDb>,
    transport: Arc<dyn crate::secret::vault::SecretUseTransport>,
) -> io::Result<(
    ssh::Runtime,
    crate::secret_proxy::LocalDelivery,
    Option<secret_handover::GitPolicy>,
)> {
    let db = db.ok_or_else(invalid)?;
    let context = crate::local_secret::approval::Context {
        stamp: authorization.stamp().clone(),
        project_root: local.project,
        session: local.session,
        task_id: Some(task.paths.task_id.clone()),
        approval_waits: Some(waits.clone()),
        argv: Vec::new(),
        workdir: String::new(),
        purpose: String::new(),
    };
    let call = CallSession::new(leader, unsafe { libc::geteuid() }, Program::Ssh)
        .map_err(|_| invalid())?;
    let ssh = ssh::Runtime::restore(
        task,
        local.ssh,
        descriptors,
        call,
        context.clone(),
        lifetime.stamp(),
        db.clone(),
        transport.clone(),
    )
    .ok_or_else(invalid)?;
    let (remote, sources) = if let Some(git) = &local.git {
        let plan = ssh.recovered_plan();
        let caller_git = git
            .caller_git
            .verify(plan, Program::Git)
            .ok_or_else(invalid)?;
        let https = git
            .caller_https
            .verify(plan, Program::Git)
            .ok_or_else(invalid)?;
        // The hand-over has only caller identities. Reapply the source policy
        // to the installations that are present now.
        let source_git =
            crate::secret_proxy::git_helper::SourceGit::select(&caller_git, plan.clone());
        #[cfg(any(test, feature = "test-support"))]
        let fixture = super::test_sources::current().and_then(|setup| {
            crate::secret_proxy::GitSources::with_test_sources(
                context.clone(),
                db.clone(),
                lifetime.stamp(),
                source_git.clone(),
                &setup,
            )
        });
        #[cfg(not(any(test, feature = "test-support")))]
        let fixture: Option<crate::secret_proxy::GitSources> = None;
        let sources = fixture
            .or_else(|| {
                crate::secret_proxy::GitSources::with_transport(
                    context,
                    db,
                    lifetime.stamp(),
                    source_git,
                    transport,
                )
            })
            .ok_or_else(invalid)?;
        (
            Some(https),
            Some(Arc::new(sources) as Arc<dyn crate::secret_proxy::GitApproval>),
        )
    } else {
        (None, None)
    };
    let delivery = crate::secret_proxy::LocalDelivery::new(remote).with_sources(sources);
    Ok((ssh, delivery, local.git))
}

fn recovered_transport(
    session: &str,
) -> io::Result<Arc<dyn crate::secret::vault::SecretUseTransport>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(fixture) = super::test_sources::current() {
        return Ok(fixture.vault);
    }
    Ok(Arc::new(
        crate::secret::transport::for_recovered_command(session)
            .ok_or(io::ErrorKind::NotConnected)?,
    ))
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
