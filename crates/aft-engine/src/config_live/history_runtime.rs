use super::{tier_for, TierSource};
use crate::backup::boundary::{
    current_history_admission, BoundarySetting, HistoryAdmission, HistoryBoundary,
};
use crate::config_resolve::{strict_tier_error, ConfigMode, SwitchValue};
use crate::context::{App, AppContext};
use crate::harness::Harness;
use crate::subc_config::{ApprovedUser, ApprovedUserSnapshot};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct HistoryRoots(Mutex<HashMap<PathBuf, Arc<StorageHistory>>>);

/// A storage root can serve many project actors. It has one boundary and one
/// set of user-tier host decisions, independent of any actor's merged config.
pub(crate) struct StorageHistory {
    root: PathBuf,
    boundary: Arc<HistoryBoundary>,
    policy: Mutex<Policy>,
}

#[derive(Default)]
struct Policy {
    source: Option<Observation>,
    hosts: HashMap<Harness, bool>,
    retry: Option<BoundarySetting>,
    failed: bool,
}

#[derive(Clone)]
pub(super) struct Observation {
    user: ApprovedUserSnapshot,
    source: Option<ApprovedUser>,
    accepted: bool,
    subc: bool,
}

impl Observation {
    pub(super) fn approved(source: &ApprovedUser, user: ApprovedUserSnapshot) -> Self {
        Self {
            user,
            source: Some(source.clone()),
            accepted: true,
            subc: true,
        }
    }

    pub(super) fn prepared(source: &(Option<ApprovedUser>, ApprovedUserSnapshot)) -> Self {
        Self {
            user: source.1.clone(),
            source: source.0.clone(),
            accepted: true,
            subc: true,
        }
    }

    pub(super) fn standalone(user: &TierSource, subc: bool) -> Option<Self> {
        use crate::subc_config::UserViewProvenance;
        Some(Self {
            user: ApprovedUserSnapshot {
                tier: tier_for(user)?,
                revision: 0,
                provenance: UserViewProvenance {
                    verified: user.from_file,
                    backup_enabled_omitted: false,
                },
            },
            source: None,
            accepted: true,
            subc,
        })
    }

    pub(super) fn rejected(mut self) -> Self {
        self.accepted = false;
        self
    }

    pub(super) fn pending(mut self) -> Self {
        self.user.tier.doc = "{}".into();
        self.accepted = false;
        self
    }

    fn mode(&self) -> ConfigMode<'static> {
        if self.subc {
            ConfigMode::Subc(None)
        } else {
            ConfigMode::Standalone
        }
    }

    fn current(&self) -> bool {
        self.source.as_ref().is_none_or(|source| {
            source.user_snapshot_with_provenance().revision == self.user.revision
        })
    }

    fn same_approved_revision(&self, other: &Self) -> bool {
        self.user.revision == other.user.revision
            && self
                .source
                .as_ref()
                .zip(other.source.as_ref())
                .is_some_and(|(a, b)| a.uses_user(b))
    }

    fn base(&self) -> BoundarySetting {
        match self.user.local_history_switch(None, self.mode()).base {
            SwitchValue::Value(false) => BoundarySetting::Off,
            SwitchValue::Unusable => BoundarySetting::Unusable,
            SwitchValue::Value(true) | SwitchValue::Absent
                if self.accepted
                    && self.user.provenance.verified
                    && strict_tier_error(&self.user.tier, None).is_none() =>
            {
                BoundarySetting::On
            }
            _ => BoundarySetting::Keep,
        }
    }

    fn host(&self, harness: &Harness) -> Option<bool> {
        let switch = self.user.local_history_switch(Some(harness), self.mode());
        match switch.host {
            SwitchValue::Value(false) | SwitchValue::Unusable => Some(false),
            SwitchValue::Value(true) | SwitchValue::Absent
                if self.accepted
                    && self.user.provenance.verified
                    && !switch.host_rejected
                    && !switch.host_discarded
                    && strict_tier_error(&self.user.tier, Some(harness)).is_none() =>
            {
                Some(true)
            }
            _ => None,
        }
    }
}

impl HistoryRoots {
    pub(super) fn at(&self, root: &Path) -> Arc<StorageHistory> {
        self.0
            .lock()
            .entry(root.to_owned())
            .or_insert_with(|| {
                Arc::new(StorageHistory {
                    root: root.to_owned(),
                    boundary: Arc::new(HistoryBoundary::default()),
                    policy: Mutex::new(Policy::default()),
                })
            })
            .clone()
    }
}

impl StorageHistory {
    fn admit_transfer(&self, from: &Harness, to: Option<&Harness>) -> HistoryAdmission {
        let policy = self.policy.lock();
        let enabled = |harness: &Harness| {
            let Some(source) = &policy.source else {
                return policy.hosts.get(harness).copied().unwrap_or(true);
            };
            // A rejected user settings update can carry an explicit opt-out even
            // though none of its other settings became effective.
            if let Some(enabled) = policy.hosts.get(harness) {
                return *enabled;
            }
            let switch = source
                .user
                .local_history_switch(Some(harness), source.mode());
            !switch.host_rejected
                && !matches!(
                    switch.host,
                    SwitchValue::Value(false) | SwitchValue::Unusable
                )
        };
        self.boundary.admit(enabled(from) && to.is_none_or(enabled))
    }

    pub(super) fn commit(&self, mut source: Option<Observation>, bind: bool) -> io::Result<()> {
        let mut policy = self.policy.lock();
        if bind
            && source
                .as_ref()
                .zip(policy.source.as_ref())
                .is_some_and(|(new, last)| new.same_approved_revision(last))
        {
            if !policy.failed {
                return Ok(());
            }
            source = policy.source.clone();
        }
        let current = || source.as_ref().is_none_or(Observation::current);
        if !current() {
            return Ok(());
        }
        let setting = source
            .as_ref()
            .map_or(BoundarySetting::Keep, Observation::base);
        let result = self
            .boundary
            .commit(&self.root, || current().then_some(setting));
        if current() {
            if let Some(source) = source {
                for (host, enabled) in &mut policy.hosts {
                    if let Some(next) = source.host(host) {
                        *enabled = next;
                    }
                }
                policy.source = Some(source);
            }
            policy.retry = self.boundary.needs_read_retry().then_some(setting);
            policy.failed = result.is_err();
        }
        result
    }

    pub(super) fn is_off(&self) -> bool {
        matches!(
            self.boundary.admit(true).require_named(),
            Err(crate::error::AftError::BackupsDisabled)
        )
    }

    fn peek(&self, harness: &Harness) -> Option<HistoryAdmission> {
        let base = self.boundary.admit(true);
        if matches!(
            base.require_named(),
            Err(crate::error::AftError::BackupsDisabled)
        ) {
            return Some(base);
        }
        let policy = self.policy.try_lock()?;
        Some(self.boundary.admit(*policy.hosts.get(harness)?))
    }

    fn admit(&self, ctx: &AppContext, harness: Option<&Harness>, retry: bool) -> HistoryAdmission {
        if self.is_off() && !self.boundary.needs_read_retry() {
            return self.boundary.admit(false);
        }
        // A transient read failure leaves an unfinished configuration commit.
        // Only that case takes the reload lock or touches disk during admission.
        let _reload = (retry && self.boundary.needs_read_retry())
            .then(|| ctx.config_live().reload_lock.lock());
        let mut policy = self.policy.lock();
        let enabled = harness.is_none_or(|harness| {
            if let Some(enabled) = policy.hosts.get(harness) {
                return *enabled;
            }
            let enabled = policy
                .source
                .as_ref()
                .and_then(|source| source.host(harness))
                .unwrap_or(true);
            policy.hosts.insert(harness.clone(), enabled);
            enabled
        });
        if _reload.is_some() && enabled {
            if let Some(setting) = policy.retry {
                let result = self.boundary.commit(&self.root, || {
                    policy
                        .source
                        .as_ref()
                        .is_none_or(Observation::current)
                        .then_some(setting)
                });
                if let Err(ref error) = result {
                    tracing::warn!(error = %error, "could not retry local history settings");
                }
                policy.retry = self.boundary.needs_read_retry().then_some(setting);
                policy.failed = result.is_err();
            }
        }
        self.boundary.admit(enabled)
    }
}

impl App {
    /// Boundary shared by standalone stores opened by detached management operations.
    pub fn history_boundary_for_transfer(&self, storage: &Path) -> Arc<HistoryBoundary> {
        self.history_roots().at(storage).boundary.clone()
    }

    /// Management copies can be detached from a project. Sample both hosts
    /// from the same user observation and boundary publication for this root.
    pub fn admit_history_transfer(
        &self,
        storage: &Path,
        from: &Harness,
        to: Option<&Harness>,
    ) -> HistoryAdmission {
        self.history_roots().at(storage).admit_transfer(from, to)
    }
}

impl AppContext {
    /// Transport preflight may report a known refusal, but it does not wait
    /// behind a settings change or perform the record's retry on the frame loop.
    pub fn peek_local_history(&self, harness: &Harness) -> Option<HistoryAdmission> {
        let runtime = self.config_live().history.try_read()?.clone()?;
        runtime.peek(harness)
    }

    pub(super) fn bind_history_runtime(&self, storage: &Path) -> Arc<StorageHistory> {
        let runtime = self.app().history_roots().at(storage);
        let state = &self.config_live().history;
        if state
            .read()
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &runtime))
        {
            self.backup()
                .lock()
                .use_history_boundary(runtime.boundary.clone());
            // A bind must not wait for a checkpoint command that holds its store.
            self.checkpoint_namespace_request()
                .use_history_boundary(runtime.boundary.clone());
            *state.write() = Some(runtime.clone());
        }
        runtime
    }

    /// The caller's session selects the host; the latest bind of this actor
    /// does not. Nested dispatch keeps the admission already on the request.
    pub fn admit_local_history(&self, harness: Option<&Harness>) -> HistoryAdmission {
        current_history_admission().unwrap_or_else(|| self.history_for(harness, true))
    }

    pub(crate) fn history_for(&self, harness: Option<&Harness>, retry: bool) -> HistoryAdmission {
        self.complete_history_cache_release();
        let runtime = self.config_live().history.read().clone();
        if let Some(runtime) = runtime {
            return runtime.admit(self, harness, retry);
        }
        if self.config().backup.enabled == Some(false) {
            return HistoryBoundary::default().admit(false);
        }
        if retry {
            self.backup().lock().history_admission()
        } else {
            self.backup().try_lock().map_or_else(
                || HistoryBoundary::default().admit(true),
                |backup| backup.history_admission(),
            )
        }
    }

    pub(super) fn schedule_history_cache_release(&self) {
        self.config_live()
            .history_cache_release_pending
            .store(true, Ordering::Release);
        self.complete_history_cache_release();
    }

    /// Toggles must not wait for a store held by an in-flight writer. Its
    /// completion or the next history admission retries the memory release.
    #[doc(hidden)]
    pub fn complete_history_cache_release(&self) {
        let pending = &self.config_live().history_cache_release_pending;
        if !pending.load(Ordering::Acquire) || !pending.swap(false, Ordering::AcqRel) {
            return;
        }
        let backup = self
            .backup()
            .try_lock()
            .map(|mut store| store.release_memory());
        let checkpoints = self
            .checkpoint()
            .try_lock()
            .map(|mut store| store.release_history_cache());
        if backup.is_none() || checkpoints.is_none() {
            pending.store(true, Ordering::Release);
        }
    }
}
