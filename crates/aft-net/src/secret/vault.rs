//! Request-addressed vault access. Every outgoing use names its real target;
//! material is zeroized after that request and is never cached between uses.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use secret_rules::audit::AuditRecordV1;

use super::port_targets::{self, PortTargets};
use super::vault_card::VaultFault;
use super::wire::{
    self, ApiKeyTarget, ApprovalRequest, FiledCard, NotFoundReason, ReleasedApiKey,
    SecretUseAnswer, SecretUseReply, SecretUseRequest,
};

/// Key bytes for one request or fetch hop.
///
/// Held in a buffer that is wiped when it drops and never reused across
/// requests (a grant may release different bytes after a rotation). `Debug`
/// prints the length only.
pub struct Material(Vec<u8>);

impl Material {
    /// Take ownership of key bytes.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The key bytes.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    /// The key's length in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the material is empty, which no admissible key is.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for Material {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

impl std::fmt::Debug for Material {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Material")
            .field("len", &self.0.len())
            .finish()
    }
}

/// Overwrite a byte buffer with zeros, in a way the compiler may not drop as
/// dead. AFT reaches this through material buffers, whose contents must not
/// outlive their one request.
pub fn zeroize(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, aligned pointer to one initialized `u8`,
        // and a volatile store is the only way to keep the wipe from being
        // optimized away for a buffer that is about to be freed.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// What the vault says about one concrete outgoing request.
#[derive(Debug)]
pub enum UseAnswer {
    /// Key and location for this request only.
    Released(ReleasedApiKey),
    /// The vault is waiting for the user's answer.
    ApprovalRequired(ApprovalRequest),
    /// The vault filed the approval card itself, and it is open: repeat the
    /// same request.
    CardFiled(FiledCard),
    /// The vault has no key for this use. Forwarding the literal placeholder
    /// reveals no key. A vault that gives no reason, or one that AFT doesn't
    /// know, leaves it out here.
    NotFound(Option<NotFoundReason>),
    /// No vault can be asked. Never permits substitution.
    Unavailable,
    /// Transport, grammar, setup, and store failures never permit substitution.
    Failed(VaultFault),
}

/// Why `audit` did not take a record.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AuditError {
    /// The record failed its key or scope check; the detail names the field,
    /// never a value.
    Invalid {
        /// Which check failed, in plain text.
        detail: String,
    },
    /// The sink could not be reached.
    Unavailable {
        /// Plain-text detail.
        detail: String,
    },
}

/// Request-addressed release and local audit reporting.
///
/// Both scopes are [`crate::secret::SecretScope`] values the daemon stamped,
/// never tool arguments or session ids.
pub trait SecretVault: Send + Sync {
    /// Ask once for every outgoing request, including repeated requests after
    /// approval. The vault audits uses and may rotate material between calls.
    fn use_secret(
        &self,
        scope: &crate::secret::SecretScope,
        label: &str,
        target: &ApiKeyTarget,
    ) -> UseAnswer;

    /// The hosts on other ports than 443 that the named keys may go to. Without
    /// an answer AFT opens no connection to such a port.
    fn port_targets(
        &self,
        _scope: &crate::secret::SecretScope,
        _names: &[String],
    ) -> Result<PortTargets, VaultFault> {
        Err(VaultFault::NoRoute)
    }

    /// Hand one record to the vault's audit sink.
    fn audit(&self, record: &AuditRecordV1) -> Result<(), AuditError>;

    /// Whether this vault can ever hand key bytes to AFT. A launch hardens the
    /// process (no core dumps; non-dumpable on Linux) before talking to a vault
    /// that can. The hardening is irreversible and on Linux costs the daemon
    /// its own /proc counters, so a vault that never releases material skips it.
    fn can_release_material(&self) -> bool {
        true
    }
}

/// Standalone processes have no attested AFT identity and cannot ask the vault.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableVault;

impl SecretVault for UnavailableVault {
    fn use_secret(
        &self,
        _scope: &crate::secret::SecretScope,
        _label: &str,
        _target: &ApiKeyTarget,
    ) -> UseAnswer {
        UseAnswer::Unavailable
    }

    fn audit(&self, _record: &AuditRecordV1) -> Result<(), AuditError> {
        // The record's own checks already ran; there is simply nowhere to send
        // it until the vault's shape is live. Count it rather than drop it.
        UNRECORDED_AUDIT_RECORDS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn can_release_material(&self) -> bool {
        false
    }
}

static UNRECORDED_AUDIT_RECORDS: AtomicU64 = AtomicU64::new(0);

/// How many audit records the production vault accepted with no sink to write
/// them to, so a future sink can report the gap instead of losing it.
pub fn unrecorded_audit_records() -> u64 {
    UNRECORDED_AUDIT_RECORDS.load(Ordering::Relaxed)
}

/// Milliseconds since the Unix epoch, for a record's `timestamp_ms`.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// The transport one `secret.use` call travels on.
///
/// Production opens a scoped management-surface route to the vault module and
/// carries the request envelope; tests install a fake. The request is the
/// contract's `params`, so a transport never has to know the grammar.
pub trait SecretUseTransport: Send + Sync {
    fn secret_local_use(
        &self,
        _request: &crate::local_secret::statement::Request,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        Err("local secret transport unavailable".into())
    }
    /// Send `params` as a `secret.use` call and return the reply body: either
    /// `{"result": …}` or an error object (§15, §1a).
    fn secret_use(&self, params: serde_json::Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String>;

    /// End one program-input start on its original scoped vault route.
    fn secret_cancel(
        &self,
        _request: &crate::local_secret::statement::program_input::Cancel,
    ) -> crate::local_secret::statement::program_input::CancelAnswer {
        crate::local_secret::statement::program_input::CancelAnswer::Unavailable
    }

    /// Send `params` as a `secret.targets` call and return the reply body.
    fn secret_targets(
        &self,
        _params: serde_json::Value,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        Err("secret.targets unavailable".into())
    }

    /// Send one `secret.ssh_sign` request and return only that call's reply.
    /// The signed reply has no key member, so transports must preserve this
    /// request/reply association. Unimplemented routes fail closed.
    fn secret_ssh_sign(
        &self,
        _params: serde_json::Value,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        Err("secret.ssh_sign unavailable".into())
    }
}

/// The real client: `secret.use` over the daemon's transport (§15).
///
/// AFT is one of only two senders the vault admits, and it receives only API
/// keys. Each reply belongs to the real target supplied with that call.
pub struct SubcSecretVault {
    transport: std::sync::Arc<dyn SecretUseTransport>,
}

impl std::fmt::Debug for SubcSecretVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubcSecretVault").finish_non_exhaustive()
    }
}

impl SubcSecretVault {
    /// Build the client over `transport`.
    pub fn new(transport: std::sync::Arc<dyn SecretUseTransport>) -> Self {
        Self { transport }
    }

    /// Local programs and name-less proxy selection use their own closed codec;
    /// the existing named placeholder contract is deliberately unchanged.
    pub fn use_local_secret(
        &self,
        request: &crate::local_secret::statement::Request,
    ) -> Result<
        crate::local_secret::statement::Answer,
        crate::local_secret::refusal::Refusal<'static>,
    > {
        let bytes = if request.to_params()["target"]["scheme"] == "https" {
            self.transport.secret_use(request.to_params())
        } else {
            self.transport.secret_local_use(request)
        }
        .map_err(|_| crate::local_secret::refusal::Refusal::SecretApprovalUnavailable)?;
        local_secret_outcome(
            request,
            crate::local_secret::statement::decode_answer(request, &bytes)?,
        )
    }

    /// Send one `secret.use` call for `label` and read the answer.
    fn call(
        &self,
        scope: &crate::secret::SecretScope,
        label: &str,
        target: wire::Target,
    ) -> Result<SecretUseAnswer, VaultFault> {
        let request = SecretUseRequest::new(label, scope.stamp(), target);
        let body = self
            .transport
            .secret_use(request.to_params())
            .map_err(|detail| VaultFault::from_transport(&detail))?;
        super::wire_owned::parse(&body).map_err(|_| VaultFault::UnreadableReply)
    }
}

pub fn local_secret_outcome(
    request: &crate::local_secret::statement::Request,
    answer: crate::local_secret::statement::Answer,
) -> Result<crate::local_secret::statement::Answer, crate::local_secret::refusal::Refusal<'static>>
{
    // Retrying never helps when the vault's local-programs switch is off, so
    // this gets its own refusal instead of "approval unavailable; try again".
    if matches!(
        answer,
        crate::local_secret::statement::Answer::LocalProgramsDisabled
    ) {
        Err(
            crate::local_secret::refusal::Refusal::SecretVaultFeatureOff {
                program: request.program(),
            },
        )
    } else {
        Ok(answer)
    }
}

impl SecretVault for SubcSecretVault {
    fn use_secret(
        &self,
        scope: &crate::secret::SecretScope,
        label: &str,
        target: &ApiKeyTarget,
    ) -> UseAnswer {
        match self.call(scope, label, wire::Target::ApiKey(target.clone())) {
            Ok(SecretUseAnswer::Reply(SecretUseReply::ReleasedApiKey(key))) => {
                UseAnswer::Released(key)
            }
            Ok(SecretUseAnswer::Reply(SecretUseReply::ApprovalRequired(request))) => {
                UseAnswer::ApprovalRequired(request)
            }
            Ok(SecretUseAnswer::Reply(SecretUseReply::CardFiled(card))) if card.is_open() => {
                UseAnswer::CardFiled(card)
            }
            Ok(SecretUseAnswer::Reply(SecretUseReply::CardFiled(_))) => {
                UseAnswer::Failed(VaultFault::NoCardSaved)
            }
            Ok(SecretUseAnswer::Reply(SecretUseReply::ReleasedLogin(_))) => {
                UseAnswer::Failed(VaultFault::UnreadableReply)
            }
            Ok(SecretUseAnswer::Refused(error)) if error.code == "not_found" => {
                UseAnswer::NotFound(error.reason)
            }
            Ok(SecretUseAnswer::Refused(error)) => UseAnswer::Failed((&error).into()),
            Ok(SecretUseAnswer::Rejected(error)) => UseAnswer::Failed(VaultFault::Refused {
                code: wire::vault_code(&error.code).to_owned(),
                transient: false,
                reason: None,
            }),
            Err(fault) => UseAnswer::Failed(fault),
        }
    }

    fn port_targets(
        &self,
        scope: &crate::secret::SecretScope,
        names: &[String],
    ) -> Result<PortTargets, VaultFault> {
        let mut targets = PortTargets::default();
        for names in names.chunks(port_targets::NAMES) {
            let body = self
                .transport
                .secret_targets(port_targets::params(names, scope.stamp()))
                .map_err(|detail| VaultFault::from_transport(&detail))?;
            targets.extend(port_targets::parse(&body)?);
        }
        Ok(targets)
    }

    fn audit(&self, _record: &AuditRecordV1) -> Result<(), AuditError> {
        // The contract has no AFT-facing sink yet; the production stand-in's
        // counter is the honest record until one lands.
        UNRECORDED_AUDIT_RECORDS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// The fake vault, compiled only for tests or an explicitly feature-enabled
/// build.
#[cfg(any(any(test, feature = "test-support"), feature = "secret-test-fake"))]
pub mod fake;
