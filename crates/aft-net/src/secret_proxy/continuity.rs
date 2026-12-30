//! On restart, re-release credentials before contacting a server that saw
//! them. The journal stores selectors, not credentials. A replaced credential
//! can only scrub its new value: the vault does not return a stable revision.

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

    pub(super) async fn prime_saved(&self, authority: &ConnectAuthority) -> Result<(), Refusal> {
        let Some(pending) = self
            .continuity
            .get()
            .and_then(|journal| journal.pending(authority))
        else {
            return Ok(());
        };
        let mut pending = pending.lock().await;
        for selector in &*pending {
            let CredentialSelector::Saved { label, target } = selector else {
                return Err(Refusal::new(Reason::GenerationInvalid));
            };
            if !self.config.scanned_labels.contains(label) {
                return Err(Refusal::for_label(Reason::UnscannedLabel, label));
            }
            let answer = self
                .approvals
                .use_planned_with_metadata(
                    label,
                    target,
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
                Ok(UseAnswer::Released(_)) => (),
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
        pending.clear();
        Ok(())
    }

    pub(super) async fn prime_git(
        &self,
        authority: &ConnectAuthority,
        peer: Option<&super::GitPeer>,
    ) -> Result<(), Refusal> {
        use crate::local_secret::git_proxy::{basic, classify};
        let Some(pending) = self
            .continuity
            .get()
            .and_then(|journal| journal.pending(authority))
        else {
            return Ok(());
        };
        let mut pending = pending.lock().await;
        if pending.is_empty() {
            return Ok(());
        }
        let unavailable = || Refusal::new(Reason::ConnectCaller);
        let local = self.local.as_ref().ok_or_else(unavailable)?;
        let peer = peer
            .filter(|peer| local.recheck(peer))
            .ok_or_else(unavailable)?;
        let sources = local.sources.as_ref().ok_or_else(unavailable)?;
        let _waiting = super::git_request::ApprovalWait::new(self);
        for selector in &*pending {
            let CredentialSelector::Git { path, push, source } = selector else {
                return Err(Refusal::new(Reason::GenerationInvalid));
            };
            let service = if *push {
                "git-receive-pack"
            } else {
                "git-upload-pack"
            };
            let (method, target) = if path.ends_with("/info/refs") {
                (hyper::Method::GET, format!("{path}?service={service}"))
            } else {
                (hyper::Method::POST, path.clone())
            };
            let uri = target.parse().map_err(|_| unavailable())?;
            let endpoint = classify(&method, &uri).ok_or_else(unavailable)?;
            let approved = match sources
                .approve(peer, &authority.host, &endpoint, Some(*source))
                .await
            {
                Ok(Some(approved)) if approved.git_source() == Some(*source) => approved,
                Ok(Some(_)) => return Err(unavailable()),
                Ok(None) => return Err(unavailable()),
                Err(error) => {
                    local.refused(error);
                    return Err(unavailable());
                }
            };
            let masked = approved
                .deliver(|credential| {
                    let _gate = self.material_gate.lock();
                    if !local.recheck(peer) {
                        return Err(());
                    }
                    self.install("git", credential.password.expose())?;
                    self.install_basic_payload("git", &basic(&credential)[6..])
                })
                .await;
            match masked {
                Ok(Ok(())) => (),
                Ok(Err(())) => return Err(unavailable()),
                Err(error) => {
                    local.refused(error);
                    return Err(unavailable());
                }
            }
        }
        pending.clear();
        Ok(())
    }
}
