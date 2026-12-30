//! Holds call-specific sources; only the daemon supplies approval decisions.

pub use aft_net::local_secret::authorization::Authorization;
pub use aft_net::local_secret::custody::{
    validate_sudo_password, ApprovalFuture, Approved, Credential, Result,
};
pub use aft_net::local_secret::operations::*;

use super::cards::CardDb;
use super::refusal::program_input::Reason;
use super::refusal::Refusal;
#[cfg(unix)]
use super::statement::ProxyTarget;
use crate::secret::vault::{Material, SecretUseTransport};
use std::sync::{Arc, OnceLock};
use tokio::sync::watch;

pub type ConsentRoute = (Arc<dyn Consent>, watch::Receiver<bool>);
pub type ProgramInputApproval = std::result::Result<Approved<Material>, Reason>;
type ProgramInputFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = ProgramInputApproval> + Send>>;

#[derive(Clone)]
pub struct Broker {
    pub context: Context,
    pub db: CardDb,
    pub authorization: Arc<Authorization>,
    pub consent: Arc<dyn Consent>,
    pub vault: Arc<dyn SecretUseTransport>,
    pub signer: Arc<dyn SshSigner>,
    pub helper: Arc<dyn CredentialHelper>,
    pub lost: watch::Receiver<bool>,
}

/// File and resolve consent in the daemon, using the sources the launcher
/// verified for the call. A launcher without a daemon provider fails closed.
pub struct Provider {
    pub consent: fn(&Context) -> Result<ConsentRoute>,
    pub sudo: fn(Broker, SudoRequest) -> ApprovalFuture<'static, Approved<Material>>,
    pub program_input: fn(Broker, super::statement::Request) -> ProgramInputFuture,
    pub ssh_sign: fn(Broker, SshSignRequest) -> ApprovalFuture<'static, Approved<Material>>,
    pub git: fn(Broker, GitRequest) -> ApprovalFuture<'static, Option<Approved<Credential>>>,
}

static PROVIDER: OnceLock<Provider> = OnceLock::new();

#[cfg(all(test, unix))]
pub(crate) async fn sudo_approved_for_test(
    password: Vec<u8>,
) -> (Approved<Material>, Arc<Authorization>, tempfile::TempDir) {
    use super::refusal::Program;
    fn now_ms() -> i64 {
        crate::secret::vault::now_ms().min(i64::MAX as u64) as i64
    }
    let stamp = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "kind": "head", "ref": "head", "scope_epoch": 1, "owner_authorized": true
    }))
    .unwrap();
    let authorization = Arc::new(Authorization::new(&stamp));
    let (_sender, lost) = watch::channel(false);
    let approved = Approved::new(
        Material::new(password),
        Some(now_ms() + 600_000),
        stamp,
        authorization.clone(),
        Program::Sudo,
        None,
        lost,
        now_ms,
    );
    (approved, authorization, tempfile::tempdir().unwrap())
}

pub fn install_provider(provider: Provider) {
    let _ = PROVIDER.set(provider);
}

fn provider() -> Result<&'static Provider> {
    PROVIDER.get().ok_or(Refusal::SecretApprovalUnavailable)
}

pub fn production_consent(context: &Context) -> Result<ConsentRoute> {
    (provider()?.consent)(context)
}

impl Broker {
    pub fn new(
        context: Context,
        db: CardDb,
        authorization: Arc<Authorization>,
        consent: Arc<dyn Consent>,
        vault: Arc<dyn SecretUseTransport>,
        signer: Arc<dyn SshSigner>,
        helper: Arc<dyn CredentialHelper>,
        lost: watch::Receiver<bool>,
    ) -> Self {
        Self {
            context,
            db,
            authorization,
            consent,
            vault,
            signer,
            helper,
            lost,
        }
    }

    #[cfg(unix)]
    pub fn production_sudo(
        context: Context,
        db: CardDb,
        authorization: Arc<Authorization>,
    ) -> Result<Self> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(fake) = super::sudo_approval::test_support::get(&context.session) {
            return Ok(Self::new(
                context,
                db,
                authorization,
                fake.consent,
                fake.vault,
                Arc::new(NoSudoSources),
                Arc::new(NoSudoSources),
                fake.lost,
            ));
        }
        let (consent, lost) = production_consent(&context)?;
        let vault = crate::secret::transport::for_current_command()
            .ok_or(Refusal::SecretApprovalUnavailable)?;
        Ok(Self::new(
            context,
            db,
            authorization,
            consent,
            Arc::new(vault),
            Arc::new(NoSudoSources),
            Arc::new(NoSudoSources),
            lost,
        ))
    }

    pub async fn sudo(self, request: SudoRequest) -> Result<Approved<Material>> {
        (provider()?.sudo)(self, request).await
    }

    pub async fn program_input(self, request: super::statement::Request) -> ProgramInputApproval {
        (provider().map_err(Reason::Other)?.program_input)(self, request).await
    }

    pub async fn ssh_sign(self, request: SshSignRequest) -> Result<Approved<Material>> {
        (provider()?.ssh_sign)(self, request).await
    }

    pub async fn git(self, request: GitRequest) -> Result<Option<Approved<Credential>>> {
        (provider()?.git)(self, request).await
    }
}

#[cfg(unix)]
struct NoSudoSources;
#[cfg(unix)]
impl SshSigner for NoSudoSources {
    fn agent_sign<'a>(&'a self, _: &'a [u8], _: &'a [u8]) -> ApprovalFuture<'a, Material> {
        Box::pin(async { Err(Refusal::SecretApprovalUnavailable) })
    }
    fn file_sign<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
        _: &'a [u8],
        _: Material,
    ) -> ApprovalFuture<'a, Material> {
        Box::pin(async { Err(Refusal::SecretApprovalUnavailable) })
    }
}
#[cfg(unix)]
impl CredentialHelper for NoSudoSources {
    fn configured(&self) -> bool {
        false
    }
    fn fill<'a>(
        &'a self,
        _: &'a ProxyTarget,
        _: &'a str,
    ) -> ApprovalFuture<'a, Option<Credential>> {
        Box::pin(async { Err(Refusal::SecretApprovalUnavailable) })
    }
}
