//! The journal stores selectors, not credentials. After a restart a saved-key
//! request primes its server's scrubbers; Git reacquires only the credential for
//! the operation that asked. A different host can still echo an old key, as can
//! the original host after a rotation: the vault exposes no stable revision.

use super::diagnostics::{Reason, Refusal};
use super::{SecretProxy, State};
use crate::local_secret::operations::GitCredentialSource;
use crate::secret::requests::UseError;
use crate::secret::{ApiKeyTarget, UseAnswer};
use secret_rules::target::ConnectAuthority;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchUse {
    pub host: String,
    pub port: u16,
    pub credential: CredentialSelector,
}

impl DispatchUse {
    pub fn same_credential_at_server(&self, other: &Self) -> bool {
        self.host == other.host
            && self.port == other.port
            && self.credential.same_credential(&other.credential)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum CredentialSelector {
    Saved {
        label: String,
        target: ApiKeyTarget,
    },
    Git {
        path: String,
        push: bool,
        source: GitCredentialSource,
    },
}

impl CredentialSelector {
    fn same_credential(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Saved { label, .. }, Self::Saved { label: other, .. }) => label == other,
            _ => self == other,
        }
    }
}

/// A successful record must be visible to a new AFT before the caller dispatches.
pub trait DispatchJournal: Send + Sync {
    fn record(&self, dispatch: DispatchUse) -> io::Result<()>;
    fn disable(&self) -> io::Result<()>;
}

pub struct Continuity {
    journal: Arc<dyn DispatchJournal>,
    pending: HashMap<(String, u16), tokio::sync::Mutex<Vec<CredentialSelector>>>,
}

impl Continuity {
    pub fn new(journal: Arc<dyn DispatchJournal>, original: Vec<DispatchUse>) -> Self {
        let mut pending = HashMap::<_, Vec<_>>::new();
        for dispatch in original {
            let entries = pending.entry((dispatch.host, dispatch.port)).or_default();
            if !entries
                .iter()
                .any(|entry: &CredentialSelector| entry.same_credential(&dispatch.credential))
            {
                entries.push(dispatch.credential);
            }
        }
        Self {
            journal,
            pending: pending
                .into_iter()
                .map(|(server, uses)| (server, tokio::sync::Mutex::new(uses)))
                .collect(),
        }
    }

    pub(super) fn contains(&self, authority: &ConnectAuthority) -> bool {
        self.pending
            .contains_key(&(authority.host.clone(), authority.port))
    }

    pub(super) fn pending(
        &self,
        authority: &ConnectAuthority,
    ) -> Option<&tokio::sync::Mutex<Vec<CredentialSelector>>> {
        self.pending.get(&(authority.host.clone(), authority.port))
    }
}

impl SecretProxy {
    pub fn set_continuity(&self, continuity: Continuity) -> Result<(), super::ProxyError> {
        self.state
            .continuity
            .set(continuity)
            .map_err(|_| super::ProxyError::Initialization("proxy dispatch journal"))
    }
}

impl State {
    pub(super) fn disable_handover(&self) -> Result<(), Refusal> {
        if let Some(continuity) = self.continuity.get() {
            continuity
                .journal
                .disable()
                .map_err(|_| Refusal::new(Reason::AuditFailed))?;
        }
        Ok(())
    }

    pub(super) fn note_dispatch(
        &self,
        authority: &ConnectAuthority,
        credential: CredentialSelector,
    ) -> Result<(), Refusal> {
        let Some(continuity) = self.continuity.get() else {
            return Ok(());
        };
        let dispatch = DispatchUse {
            host: authority.host.clone(),
            port: authority.port,
            credential,
        };
        let bytes = zeroize::Zeroizing::new(
            serde_json::to_vec(&dispatch).map_err(|_| Refusal::new(Reason::AuditFailed))?,
        );
        // The selector is built before substitution, but other inputs such as
        // an endpoint path must not write a spelling of a known key to disk.
        if self.scrub(&bytes).ok().as_deref() != Some(&bytes[..]) {
            return Err(Refusal::new(Reason::AuditFailed));
        }
        continuity
            .journal
            .record(dispatch)
            .map_err(|_| Refusal::new(Reason::AuditFailed))
    }

    pub(super) async fn prime_saved(
        &self,
        authority: &ConnectAuthority,
        requested: &[String],
    ) -> Result<PendingSaved<'_>, Refusal> {
        let Some(pending) = self
            .continuity
            .get()
            .and_then(|journal| journal.pending(authority))
        else {
            return Ok(PendingSaved(None));
        };
        let mut pending = pending.lock().await;
        let mut index = 0;
        while let Some(selector) = pending.get(index) {
            let CredentialSelector::Saved {
                label,
                target: original,
            } = selector
            else {
                return Err(Refusal::new(Reason::GenerationInvalid));
            };
            if !self.config.scanned_labels.contains(label) {
                return Err(Refusal::for_label(Reason::UnscannedLabel, label));
            }
            if requested.contains(label) {
                // The normal release for this request validates the deposit
                // location and supplies the material. Do not consume a card
                // in a second release just to prime its scrubber.
                index += 1;
                continue;
            }
            let answer = self
                .approvals
                .use_planned_with_metadata(
                    label,
                    original,
                    |_| Ok(()),
                    |bytes| {
                        self.install(label, bytes)
                            .map_err(|_| UseError::KeyNotUsable)
                    },
                    |_| async { Ok(()) },
                    |_| {},
                )
                .await;
            match answer {
                Ok(UseAnswer::Released(_)) => {
                    pending.remove(index);
                }
                Ok(UseAnswer::Failed(fault)) => {
                    return Err(Refusal::vault_unavailable(label, fault.code()))
                }
                Err(UseError::Declined) => {
                    return Err(Refusal::for_label(Reason::ApprovalDeclined, label))
                }
                Err(UseError::Expired) => {
                    return Err(Refusal::for_label(Reason::ApprovalExpired, label))
                }
                Err(UseError::Cancelled) => {
                    return Err(Refusal::for_label(Reason::ApprovalWithdrawn, label))
                }
                Err(UseError::StillOpen { .. }) => {
                    return Err(Refusal::for_label(Reason::ApprovalPendingAtDeadline, label))
                }
                _ => {
                    return Err(Refusal::vault_unavailable(
                        label,
                        crate::secret::VaultFault::NoRoute.code(),
                    ))
                }
            }
        }
        Ok(PendingSaved(Some(pending)))
    }

    pub(super) async fn git_after_restart(
        &self,
        authority: &ConnectAuthority,
        verified_git: bool,
    ) -> Result<PendingGit<'_>, Refusal> {
        let Some(pending) = self
            .continuity
            .get()
            .and_then(|journal| journal.pending(authority))
        else {
            return Ok(PendingGit(None));
        };
        let pending = pending.lock().await;
        if !pending.is_empty() && !verified_git {
            return Err(Refusal::new(Reason::ConnectCaller));
        }
        Ok(PendingGit(Some(pending)))
    }
}

type Pending<'a> = Option<tokio::sync::MutexGuard<'a, Vec<CredentialSelector>>>;

pub(super) struct PendingSaved<'a>(Pending<'a>);

impl PendingSaved<'_> {
    pub(super) fn released(&mut self, label: &str) {
        if let Some(pending) = &mut self.0 {
            pending.retain(|entry| !matches!(entry, CredentialSelector::Saved { label: name, .. } if name == label));
        }
    }

    pub(super) fn finish(self) -> Result<(), Refusal> {
        if let Some(CredentialSelector::Saved { label, .. }) =
            self.0.as_deref().and_then(|pending| pending.first())
        {
            return Err(Refusal::for_label(Reason::VaultUnavailable, label));
        }
        Ok(())
    }
}

pub(super) struct PendingGit<'a>(Pending<'a>);

impl PendingGit<'_> {
    pub(super) fn source(
        &self,
        endpoint: &crate::local_secret::git_proxy::Endpoint,
    ) -> Result<Option<GitCredentialSource>, Refusal> {
        let mut source = None;
        for entry in self.0.as_deref().into_iter().flatten() {
            if !same_git_operation(entry, endpoint) {
                continue;
            }
            if let CredentialSelector::Git { source: known, .. } = entry {
                if source.is_some_and(|previous| previous != *known) {
                    return Err(Refusal::new(Reason::ConnectCaller));
                }
                source = Some(*known);
            }
        }
        Ok(source)
    }

    pub(super) fn released(&mut self, endpoint: &crate::local_secret::git_proxy::Endpoint) {
        if let Some(pending) = &mut self.0 {
            pending.retain(|entry| !same_git_operation(entry, endpoint));
        }
    }
}

fn same_git_operation(
    entry: &CredentialSelector,
    endpoint: &crate::local_secret::git_proxy::Endpoint,
) -> bool {
    let CredentialSelector::Git { path, push, .. } = entry else {
        return false;
    };
    let suffix = if *push {
        "/git-receive-pack"
    } else {
        "/git-upload-pack"
    };
    *push == (endpoint.operation() == crate::local_secret::GitOperation::Push)
        && path
            .strip_suffix("/info/refs")
            .or_else(|| path.strip_suffix(suffix))
            .and_then(|path| path.strip_prefix('/'))
            == Some(endpoint.credential_path())
}
