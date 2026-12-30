//! Git approvals and operation tracking for each remote-helper process.

use crate::local_secret::approval::{
    self, ApprovalFuture, Broker, Credential, CredentialHelper, GitRequest, SshSigner,
};
use crate::local_secret::cards::CardDb;
use crate::local_secret::refusal::Refusal;
use crate::local_secret::statement::ProxyTarget;
use crate::local_secret::trusted_binary::TrustedBinary;
use crate::secret::vault::{Material, SecretUseTransport};
use aft_net::local_secret::git_proxy::Endpoint;
use aft_net::local_secret::operations::GitCredentialSource;
use std::sync::Arc;

type Result<T> = std::result::Result<T, Refusal<'static>>;

pub struct Sources {
    pub(super) context: approval::Context,
    pub(super) authorization: Arc<approval::Authorization>,
    db: CardDb,
    consent: Arc<dyn approval::Consent>,
    vault: Arc<dyn SecretUseTransport>,
    lost: tokio::sync::watch::Receiver<bool>,
    git: TrustedBinary,
    plan: crate::sandbox_spawn::SpawnPlan,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) helper: Option<Arc<dyn CredentialHelper>>,
}

impl Sources {
    pub(crate) fn production(
        context: approval::Context,
        db: CardDb,
        lifetime: &subc_protocol::scope::ScopeStamp,
        git: TrustedBinary,
        plan: crate::sandbox_spawn::SpawnPlan,
    ) -> Option<Self> {
        Self::with_transport(
            context,
            db,
            lifetime,
            git,
            plan,
            Arc::new(crate::secret::transport::for_current_command()?),
        )
    }

    pub(crate) fn with_transport(
        context: approval::Context,
        db: CardDb,
        lifetime: &subc_protocol::scope::ScopeStamp,
        git: TrustedBinary,
        plan: crate::sandbox_spawn::SpawnPlan,
        vault: Arc<dyn SecretUseTransport>,
    ) -> Option<Self> {
        let authorization = crate::local_secret::authorization::for_call(&context.stamp, lifetime)?;
        let (consent, lost) = approval::production_consent(&context).ok()?;
        Some(Self {
            context,
            authorization,
            db,
            consent,
            vault,
            lost,
            git,
            plan,
            #[cfg(any(test, feature = "test-support"))]
            helper: None,
        })
    }

    /// The production construction with a test's approval route, vault and
    /// credential helper. The Git installation is still the verified one.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_test_sources(
        context: approval::Context,
        db: CardDb,
        lifetime: &subc_protocol::scope::ScopeStamp,
        git: TrustedBinary,
        plan: crate::sandbox_spawn::SpawnPlan,
        setup: &crate::bash_background::secrets::test_sources::TestSources,
    ) -> Option<Self> {
        Some(Self {
            authorization: crate::local_secret::authorization::for_call(&context.stamp, lifetime)?,
            context,
            db,
            consent: setup.consent.clone(),
            vault: setup.vault.clone(),
            lost: setup.lost.clone(),
            git,
            plan,
            helper: Some(setup.helper.clone()),
        })
    }

    pub(super) fn live(&self) -> bool {
        self.authorization.hold(&self.context.stamp).is_some() && !*self.lost.borrow()
    }

    async fn approve_for_peer(
        &self,
        peer: &super::GitPeer,
        host: &str,
        endpoint: &Endpoint,
        only_source: Option<GitCredentialSource>,
    ) -> Result<Option<approval::Approved<Credential>>> {
        let mut context = self.context.clone();
        context.argv = peer.argv().to_owned();
        context.workdir = peer
            .workdir()
            .to_str()
            .ok_or(Refusal::SecretNotDelivered)?
            .to_owned();
        context.purpose.clear();
        let helper = if only_source == Some(GitCredentialSource::Vault) {
            Arc::new(NoHelper) as Arc<dyn CredentialHelper>
        } else {
            self.helper(host, endpoint.credential_path()).await?
        };
        let broker = Broker::new(
            context,
            self.db.clone(),
            self.authorization.clone(),
            self.consent.clone(),
            self.vault.clone(),
            Arc::new(NoSigner),
            helper,
            self.lost.clone(),
        );
        broker
            .git(GitRequest {
                target: ProxyTarget {
                    host: host.to_owned(),
                    path: endpoint.repository().to_owned(),
                },
                request_path: endpoint.request_path().to_owned(),
                credential_path: endpoint.credential_path().to_owned(),
                operation: endpoint.operation(),
                only_source,
            })
            .await
    }

    async fn helper(&self, host: &str, path: &str) -> Result<Arc<dyn CredentialHelper>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(helper) = &self.helper {
            return Ok(helper.clone());
        }
        Ok(Arc::new(
            super::git_helper::GitHelper::new(self.git.clone(), self.plan.clone())
                .ok_or(Refusal::SecretApprovalUnavailable)?
                .discover(host, path)
                .await,
        ))
    }

    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub fn for_test(
        context: approval::Context,
        db: CardDb,
        consent: Arc<dyn approval::Consent>,
        vault: Arc<dyn SecretUseTransport>,
        helper: Arc<dyn CredentialHelper>,
        lost: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Self {
            authorization: Arc::new(approval::Authorization::new(&context.stamp)),
            context,
            db,
            consent,
            vault,
            helper: Some(helper),
            lost,
            git: TrustedBinary::test_fixture_image(),
            plan: crate::sandbox_spawn::SpawnPlan::Unsandboxed,
        }
    }
}

impl super::GitApproval for Sources {
    fn authorization(&self) -> (&approval::Authorization, &subc_protocol::scope::ScopeStamp) {
        (&self.authorization, &self.context.stamp)
    }

    fn live(&self) -> bool {
        Self::live(self)
    }

    fn approve<'a>(
        &'a self,
        peer: &'a super::GitPeer,
        host: &'a str,
        endpoint: &'a Endpoint,
        only_source: Option<GitCredentialSource>,
    ) -> ApprovalFuture<'a, Option<approval::Approved<Credential>>> {
        Box::pin(self.approve_for_peer(peer, host, endpoint, only_source))
    }
}

struct NoHelper;
impl CredentialHelper for NoHelper {
    fn configured(&self) -> bool {
        false
    }
    fn fill<'a>(
        &'a self,
        _: &'a ProxyTarget,
        _: &'a str,
    ) -> ApprovalFuture<'a, Option<Credential>> {
        Box::pin(async { Ok(None) })
    }
}

struct NoSigner;
impl SshSigner for NoSigner {
    fn agent_sign<'a>(&'a self, _: &'a [u8], _: &'a [u8]) -> ApprovalFuture<'a, Material> {
        Box::pin(async { Err(Refusal::SecretNotDelivered) })
    }
    fn file_sign<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
        _: &'a [u8],
        _: Material,
    ) -> ApprovalFuture<'a, Material> {
        Box::pin(async { Err(Refusal::SecretNotDelivered) })
    }
}
