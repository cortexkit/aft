use super::*;
use crate::bash_background::persistence::ResolvedTask;
use crate::bash_background::secret_handover::Image;
use crate::sandbox_spawn::local_launch::{recovered_environment, RecordedProbePlan};
use crate::secret::vault::SecretUseTransport;
use serde::{Deserialize, Serialize};
use std::io;
use std::os::fd::OwnedFd;
use subc_protocol::scope::ScopeStamp;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::bash_background) struct RecoveryPolicy {
    plan: RecordedProbePlan,
    home: PathBuf,
    upstream: Option<PathBuf>,
    known_hosts: String,
    ssh: Option<Image>,
    starter: Option<crate::local_secret::ssh_starter::StarterSnapshot>,
}

impl Runtime {
    pub(in crate::bash_background::secrets) fn agent_directory(&self) -> Option<&Path> {
        self.listener.endpoint().parent()
    }

    pub(in crate::bash_background::secrets) fn recovery_policy(&self) -> Option<RecoveryPolicy> {
        Some(RecoveryPolicy {
            plan: RecordedProbePlan::for_sign_in(&self.plan)?,
            home: self.home.clone(),
            upstream: self.upstream.clone(),
            known_hosts: self.known_hosts.snapshot(),
            ssh: self.ssh.as_ref().map(Image::capture),
            starter: self.starter.as_ref().map(|starter| starter.snapshot()),
        })
    }

    pub(in crate::bash_background::secrets) fn retain_for_reader(
        &self,
        pid: u32,
    ) -> io::Result<Vec<OwnedFd>> {
        self.listener.retain_for_reader(pid)
    }

    pub(in crate::bash_background::secrets) fn detach_for_reader(&self) {
        self.listener.detach_for_reader();
    }

    pub(in crate::bash_background::secrets) fn restore(
        task: &ResolvedTask,
        policy: RecoveryPolicy,
        descriptors: Vec<OwnedFd>,
        session: CallSession,
        context: approval::Context,
        lifetime: &ScopeStamp,
        db: crate::local_secret::cards::CardDb,
        transport: Arc<dyn SecretUseTransport>,
    ) -> Option<Self> {
        let plan = policy.plan.sign_in_plan()?;
        let environment = recovered_environment(task)?;
        let ssh = match policy.ssh {
            Some(image) => Some(image.verify(&plan, Program::Ssh)?),
            None => None,
        };
        let starter = match policy.starter {
            Some(snapshot) => Some(Arc::new(Starter::from_snapshot(
                snapshot,
                task.dirs.control.path(),
            )?)),
            None => None,
        };
        let refusals = Arc::new(Mutex::new(crate::local_secret::refusal::RefusalLines::new()));
        let sink = refusals.clone();
        #[cfg(any(test, feature = "test-support"))]
        let fixture =
            super::super::test_sources::current().map(|fixture| (fixture.consent, fixture.lost));
        #[cfg(not(any(test, feature = "test-support")))]
        let fixture: Option<approval::ConsentRoute> = None;
        let (consent, lost) = fixture.or_else(|| approval::production_consent(&context).ok())?;
        let sources = Sources::new(
            context,
            lifetime,
            db,
            consent,
            transport,
            Arc::new(SocketAgent(policy.upstream.clone())),
            Arc::new(UnavailableEnrolledKeys),
            lost,
            Arc::new(move |refusal| sink.lock().unwrap_or_else(|p| p.into_inner()).push(refusal)),
        )
        .ok()?;
        let handler = Arc::new(Mutex::new(None::<helper::Handler>));
        let slot = handler.clone();
        let listener = helper::Listener::restore_ssh(
            descriptors,
            Arc::new(move |connection| {
                let handler = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
                Box::pin(async move {
                    handler.ok_or(Refusal::SecretApprovalUnavailable)?(connection).await
                })
            }),
        )
        .ok()?;
        let runtime = Self {
            listener,
            handler,
            backend: Arc::new(CallBackend {
                sources: Some(sources),
                refusals,
            }),
            plan,
            environment,
            home: policy.home,
            upstream: policy.upstream,
            known_hosts: Arc::new(KnownHosts::from_snapshot(policy.known_hosts)),
            ssh,
            starter,
            host_failure: HostFailure::in_output_of(task.paths.clone()),
            #[cfg(any(test, feature = "test-support"))]
            test_login: None,
        };
        runtime.arm(session).ok()?;
        Some(runtime)
    }

    pub(in crate::bash_background::secrets) fn recovered_plan(&self) -> &SpawnPlan {
        &self.plan
    }
}
