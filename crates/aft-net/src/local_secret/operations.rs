//! Local secret requests and source interfaces shared by launchers and the daemon.

use super::custody::{ApprovalFuture, Credential};
use super::sealed_text::SealedText;
use super::statement::{ProxyTarget, SshTarget, Undoable};
use super::{GitOperation, PendingCard, Withdrawal};
use crate::secret::consent::CardHold;
use crate::secret::vault::Material;
use crate::secret::SecretConsentRequest;
use serde_json::Value;
use std::{future::Future, path::PathBuf, pin::Pin};
use subc_protocol::scope::ScopeStamp;

/// The transport deletes stored sealed ciphertext via `consent.release_inputs`
/// immediately after reading `answer_inputs` and before returning it.
pub trait Consent: Send + Sync {
    /// The runtime for work that must outlive the command that asked, such as
    /// withdrawing its card. Without one, that work stays on the caller's runtime.
    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        None
    }
    /// Do not open a question until the broker has recovered older starts and cards.
    fn ready(&self) -> ApprovalFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn request<'a>(
        &'a self,
        params: Value,
        key: Option<&'a SealedText>,
    ) -> ApprovalFuture<'a, String>;
    fn read<'a>(&'a self, id: &'a str, first: bool) -> ApprovalFuture<'a, Value>;
    fn withdraw<'a>(
        &'a self,
        card: &'a PendingCard,
    ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>>;
    /// Take part in a card that shows the vault's statement. Dropping the result
    /// leaves the card open: the person's late yes counts for the next call, and
    /// the approval service tells the chat about it. Without a result the card
    /// stays open too, but nobody tells the chat.
    fn hold_vault_card(&self, _request: SecretConsentRequest) -> Option<CardHold> {
        None
    }
}

/// The caller supplies verified key provenance and validated userauth data.
pub trait SshSigner: Send + Sync {
    fn agent_sign<'a>(&'a self, key: &'a [u8], data: &'a [u8]) -> ApprovalFuture<'a, Material>;
    fn file_sign<'a>(
        &'a self,
        file: &'a str,
        key: &'a [u8],
        data: &'a [u8],
        passphrase: Material,
    ) -> ApprovalFuture<'a, Material>;
}

/// `configured` examines only global/system config. `fill` runs after approval,
/// without prompting, using the trusted git image and the original credential
/// path (including any trailing `.git`).
pub trait CredentialHelper: Send + Sync {
    fn configured(&self) -> bool;
    fn fill<'a>(
        &'a self,
        target: &'a ProxyTarget,
        credential_path: &'a str,
    ) -> ApprovalFuture<'a, Option<Credential>>;
}

#[derive(Clone)]
pub struct Context {
    pub stamp: ScopeStamp,
    pub project_root: PathBuf,
    pub session: String,
    /// The task that the approval is for; `None` when the task starts later.
    pub task_id: Option<String>,
    /// Observes only cards that filed successfully for this running task.
    pub approval_waits: Option<super::approval_wait::ApprovalWaits>,
    pub argv: Vec<String>,
    pub workdir: String,
    pub purpose: String,
}

pub struct SudoRequest {
    pub target_user: String,
    pub invoking_user: String,
    pub computer: String,
    pub expects: String,
    pub undoable: Undoable,
    pub door_display: Option<SudoDoorDisplay>,
}

/// A door card shows the redacted invocation, not the vault's signed argv.
pub struct SudoDoorDisplay {
    pub command: String,
    pub description: Option<String>,
}

/// Provenance comes from the identity listing; it is never an agent argument.
pub enum SshKey {
    Agent,
    Vault { credential_id: String },
    EncryptedFile { path: String },
}

pub struct SshSignRequest {
    pub source: SshKey,
    pub public_key: Vec<u8>,
    pub data: Vec<u8>,
    pub target: SshTarget,
}

pub struct SshPassphraseRequest {
    pub file: String,
    pub target: SshTarget,
}

pub struct GitRequest {
    /// The card/rule's normalized repository path, without a leading slash.
    pub target: ProxyTarget,
    /// Absolute first-request path, without query, passed unchanged to the vault.
    pub request_path: String,
    pub operation: GitOperation,
    pub credential_path: String,
    /// A recovered dispatch must reacquire from the source that supplied it.
    pub only_source: Option<GitCredentialSource>,
    /// There is no Git that AFT can start itself; the vault can still answer.
    pub source_unavailable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitCredentialSource {
    Helper,
    Vault,
}
