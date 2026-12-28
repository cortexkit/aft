use super::{tier_for, TierRead};
use crate::config::Config;
use crate::config_resolve::{
    read_local_history_switch, ConfigMode, LocalHistorySwitch, SwitchValue,
};
use crate::context::AppContext;
use crate::harness::Harness;
use crate::subc_config::{ApprovedUser, ApprovedUserSnapshot};
use std::sync::Arc;

pub(super) struct HistoryReload<'a> {
    approved: Option<(&'a ApprovedUser, u64)>,
    observed: Option<LocalHistorySwitch>,
    verified: bool,
    harness: Option<Harness>,
}

impl<'a> HistoryReload<'a> {
    pub(super) fn read(
        read: &TierRead,
        approved: Option<&(&'a ApprovedUser, ApprovedUserSnapshot)>,
        harness: Option<&Harness>,
        mode: ConfigMode<'_>,
    ) -> Self {
        let (source, observed, verified) = match approved {
            Some((source, user)) => (
                Some((*source, user.revision)),
                Some(user.local_history_switch(harness, mode)),
                user.provenance.verified,
            ),
            None => (
                None,
                match read {
                    TierRead::Use(user) => tier_for(user)
                        .as_ref()
                        .map(|tier| read_local_history_switch(tier, harness, mode)),
                    TierRead::Error(_) => None,
                },
                // Older clients may have relayed a user tier whose file is
                // absent. Only a file observation can authorize enabling here.
                matches!(read, TierRead::Use(user) if user.from_file),
            ),
        };
        Self {
            approved: source,
            observed,
            verified,
            harness: harness.cloned(),
        }
    }

    pub(super) fn is_current(&self, published: &Config) -> bool {
        published.harness == self.harness
            && self.approved.is_none_or(|(source, revision)| {
                source.user_snapshot_with_provenance().revision == revision
            })
    }

    fn explicitly_off(&self) -> bool {
        self.observed.as_ref().is_some_and(|switch| {
            switch.base == SwitchValue::Value(false)
                || matches!(
                    switch.host,
                    SwitchValue::Value(false) | SwitchValue::Unusable
                )
        })
    }

    pub(super) fn enabled_after(&self, previous: Option<bool>) -> Option<bool> {
        if self.explicitly_off() {
            return Some(false);
        }
        let Some(switch) = &self.observed else {
            return previous;
        };
        // The switch check is deliberately narrower than strict validation:
        // a discarded host block cannot turn history on, even if the reload
        // accepts the document's other settings.
        if !self.verified
            || switch.host_discarded
            || switch.host_rejected
            || matches!(switch.base, SwitchValue::Unusable | SwitchValue::Rejected)
            || switch.host == SwitchValue::Rejected
        {
            return previous;
        }
        switch.resolved_enabled
    }

    pub(super) fn rejection(&self) -> Option<String> {
        self.observed.as_ref().and_then(|switch| {
            (!switch.errors.is_empty())
                .then(|| format!("configuration rejected: {}", switch.errors.join(", ")))
        })
    }

    /// Even a rejected reload can apply a readable off; leave every other
    /// setting and the reload's error outcome alone.
    pub(super) fn keep_off(&self, ctx: &AppContext, published: &Arc<Config>) {
        if !self.explicitly_off()
            || published.backup.enabled == Some(false)
            || !self.is_current(published)
        {
            return;
        }
        let mut next = published.as_ref().clone();
        next.backup.enabled = Some(false);
        let _ = ctx.publish_config_if_current_retaining(published, next);
    }
}
