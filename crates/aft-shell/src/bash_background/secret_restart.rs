use super::persistence::{unix_millis, PersistedTask};
use super::{BgMode, BgTaskStatus};

/// Only the kind of in-memory helper attached to the launch, not its address
/// or the credentials it can supply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Helpers {
    SavedKeys,
    SignIns,
}

impl PersistedTask {
    /// Call only after replay has found a live command to keep running. An
    /// exit marker can also be replayed, but that is not a live adoption.
    pub(super) fn record_secret_helper_loss(&mut self) -> bool {
        if self.mode != BgMode::Pipes
            || self.status != BgTaskStatus::Running
            || self.remote.is_some()
            || self.secret_helpers.is_none()
            || self.secret_helpers_lost_at.is_some()
        {
            return false;
        }
        self.secret_helpers_lost_at = Some(unix_millis());
        true
    }

    pub(super) fn secret_restart_notice_at(&self) -> Option<u64> {
        let at = self.secret_helpers_lost_at?;
        if self.remote.is_some() {
            return None;
        }
        match self.secret_helpers? {
            Helpers::SavedKeys => Some(at),
            Helpers::SignIns => {
                let reason = self.status_reason.as_deref();
                (self.status == BgTaskStatus::Failed
                    && self.exit_code.is_some_and(|code| code != 0)
                    && super::registry::person_stop_label(reason).is_none()
                    && !reason.is_some_and(|reason| {
                        reason.starts_with(super::buffer::OUTPUT_LIMIT_REASON)
                            || self
                                .memory_policy
                                .as_ref()
                                .is_some_and(|policy| policy.is_stop_reason(reason))
                    }))
                .then_some(at)
            }
        }
    }
}
