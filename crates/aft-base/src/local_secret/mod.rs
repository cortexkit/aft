//! Local secret policy and wire codecs, independent of launch and daemon state.

pub mod authorization;
pub mod caller;
pub mod custody;
pub mod env_names;
pub mod git_proxy;
pub mod operations;
pub mod process_arguments;
pub mod refusal;
pub mod sealed_text;
pub mod setting;
pub mod statement;
pub mod trusted_binary;
#[cfg(windows)]
pub mod windows_job;

use serde::{Deserialize, Serialize};
use subc_protocol::scope::{ScopeKind, ScopeSelector, ScopeStamp};
use subc_protocol::Principal;

/// Authorization identity, without route workdir, project or attribution metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationStamp {
    pub owner: Principal,
    pub kind: ScopeKind,
    pub scope_ref: String,
    pub scope_epoch: u64,
}

impl From<&ScopeStamp> for AuthorizationStamp {
    fn from(stamp: &ScopeStamp) -> Self {
        Self {
            owner: stamp.owner.clone(),
            kind: stamp.kind,
            scope_ref: stamp.scope_ref.clone(),
            scope_epoch: stamp.scope_epoch,
        }
    }
}

impl AuthorizationStamp {
    pub fn selector(&self) -> ScopeSelector {
        ScopeSelector::new(
            self.owner.clone(),
            self.scope_ref.clone(),
            Some(self.scope_epoch),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOperation {
    Fetch,
    Push,
}

#[derive(Clone, Debug)]
pub struct RuleLease {
    pub scope: AuthorizationStamp,
    pub expires_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct PendingCard {
    pub elicitation_id: String,
    pub scope: AuthorizationStamp,
    pub expires_at_ms: i64,
}

/// A withdrawal ends on any reply. Without a reply the database retains the
/// card for recovery until the card expires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Withdrawal {
    Replied,
    Unavailable,
}
