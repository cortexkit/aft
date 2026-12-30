//! Authorization admission and operation identity for the Git HTTPS proxy.

use super::GitPeer;
use crate::local_secret::authorization::Authorization;
use crate::local_secret::custody::{ApprovalFuture, Approved, Credential};
use crate::local_secret::git_proxy::Endpoint;
use crate::local_secret::operations::GitCredentialSource;
use subc_protocol::scope::ScopeStamp;
use zeroize::Zeroizing;

/// The proxy supplies verified caller facts and classified Git traffic.
/// The launcher supplies approval and helper execution, not caller trust.
pub trait GitApproval: Send + Sync {
    fn authorization(&self) -> (&Authorization, &ScopeStamp);
    fn live(&self) -> bool;
    fn approve<'a>(
        &'a self,
        peer: &'a GitPeer,
        host: &'a str,
        endpoint: &'a Endpoint,
        only_source: Option<GitCredentialSource>,
    ) -> ApprovalFuture<'a, Option<Approved<Credential>>>;
}

#[derive(PartialEq, Eq)]
pub(super) struct OperationKey {
    pid: u32,
    birth: u64,
    host: String,
    repository: String,
    operation: crate::local_secret::GitOperation,
}
impl OperationKey {
    pub(super) fn new(peer: &super::GitPeer, host: &str, endpoint: &Endpoint) -> Self {
        let identity = peer.caller.identity();
        Self {
            pid: identity.pid,
            birth: identity.start_time,
            host: host.to_owned(),
            repository: endpoint.repository.clone(),
            operation: endpoint.operation,
        }
    }
}

pub(super) struct Operation {
    pub(super) key: OperationKey,
    pub(super) header: Option<Zeroizing<Vec<u8>>>,
    #[cfg(unix)]
    pub(super) selector: Option<super::CredentialSelector>,
}
