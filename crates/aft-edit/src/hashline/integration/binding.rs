//! Session-keyed hashline bindings: registration, effective mode, and lifetime.
//!
//! Registration computes edit-slot eligibility independently of schema selection,
//! derives `effective = configured_enabled AND edit_slot_survives`, and installs
//! the binding for `(canonical project root, session id)`. Request handlers capture
//! a binding guard for the duration of the call so concurrent sessions under one
//! root never share tags, stores, or schemas. Effective-value changes drain
//! in-flight guards before clearing stores.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use aft_base::edit_registration::{EditFormat, EditRegistration};

use crate::hashline::apply::RegisterStore;
use crate::hashline::snapshot::SnapshotStore;

/// Stable identity for one session under one project root.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SessionKey {
    pub root: PathBuf,
    pub session_id: String,
}

impl SessionKey {
    pub fn new(root: impl Into<PathBuf>, session_id: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            session_id: session_id.into(),
        }
    }
}

/// Configure-channel warning emitted when hashline is configured on but a slot
/// the hashline surface depends on did not survive final surface selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DowngradeWarning {
    pub code: &'static str,
    pub reason: &'static str,
}

impl DowngradeWarning {
    pub const EDIT_NOT_REGISTERED: Self = Self {
        code: "hashline_downgraded",
        reason: "edit_not_registered",
    };

    /// The `edit` slot survived but the tagged `read` slot did not, so nothing
    /// in the session could mint the `[path#TAG]` snapshots a patch addresses.
    pub const TAGGED_READ_UNAVAILABLE: Self = Self {
        code: "hashline_downgraded",
        reason: "tagged_read_unavailable",
    };

    /// JSON object for the configure-warnings channel.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "code": self.code,
            "reason": self.reason,
        })
    }
}

/// Inputs the host supplies when registering (or re-registering) a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegistrationRequest {
    /// Resolved `hashline.enabled` from Rust config_resolve.
    pub configured_enabled: bool,
    /// Host-computed flag: `edit` survived final surface selection, pruning,
    /// hoisting, and `disabled_tools`. Sessions without a host pruning layer
    /// (MCP, daemon-direct) default this to `true`.
    pub edit_slot_survives: bool,
    /// Whether the tagged `read` slot survived the same filtering. Only a tagged
    /// read mints the snapshots a hashline patch addresses, so an edit slot on
    /// its own is not a usable hashline surface.
    pub read_slot_survives: bool,
}

impl RegistrationRequest {
    pub const fn effective(self) -> bool {
        self.configured_enabled && self.edit_slot_survives && self.read_slot_survives
    }

    pub const fn should_downgrade(self) -> bool {
        self.configured_enabled && !(self.edit_slot_survives && self.read_slot_survives)
    }

    /// Which missing slot to report.
    ///
    /// The read slot is reported first because it is the harder failure to
    /// diagnose: a host can leave a perfectly good `edit` tool registered next
    /// to its own untagged read, and the resulting "I never got a hashline"
    /// symptom points at the edit tool, which is not the missing piece.
    pub const fn downgrade_warning(self) -> Option<DowngradeWarning> {
        if !self.should_downgrade() {
            return None;
        }
        if self.read_slot_survives {
            Some(DowngradeWarning::EDIT_NOT_REGISTERED)
        } else {
            Some(DowngradeWarning::TAGGED_READ_UNAVAILABLE)
        }
    }
}

/// Outcome of a completed registration attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistrationOutcome {
    pub configured_enabled: bool,
    pub edit_slot_survives: bool,
    pub read_slot_survives: bool,
    pub effective: bool,
    /// Present when configured on but edit was not registered.
    pub downgrade: Option<DowngradeWarning>,
    /// True when stores were cleared because the effective value changed.
    pub stores_cleared: bool,
    /// True when same-effective re-registration preserved snapshot/register state.
    pub stores_preserved: bool,
}

/// Session-owned hashline state installed atomically at registration.
#[derive(Debug)]
pub struct HashlineBinding {
    key: SessionKey,
    configured_enabled: bool,
    edit_slot_survives: bool,
    read_slot_survives: bool,
    effective: bool,
    snapshots: SnapshotStore,
    registers: RegisterStore,
    /// In-flight request guards holding this binding.
    in_flight: usize,
}

impl HashlineBinding {
    fn new(key: SessionKey, request: RegistrationRequest) -> Self {
        Self {
            key,
            configured_enabled: request.configured_enabled,
            edit_slot_survives: request.edit_slot_survives,
            read_slot_survives: request.read_slot_survives,
            effective: request.effective(),
            snapshots: SnapshotStore::new(),
            registers: RegisterStore::new(),
            in_flight: 0,
        }
    }

    pub fn key(&self) -> &SessionKey {
        &self.key
    }

    pub fn configured_enabled(&self) -> bool {
        self.configured_enabled
    }

    pub fn edit_slot_survives(&self) -> bool {
        self.edit_slot_survives
    }

    pub fn read_slot_survives(&self) -> bool {
        self.read_slot_survives
    }

    pub fn effective(&self) -> bool {
        self.effective
    }

    pub fn snapshots(&self) -> &SnapshotStore {
        &self.snapshots
    }

    pub fn snapshots_mut(&mut self) -> &mut SnapshotStore {
        &mut self.snapshots
    }

    pub fn registers(&self) -> &RegisterStore {
        &self.registers
    }

    pub fn registers_mut(&mut self) -> &mut RegisterStore {
        &mut self.registers
    }

    /// Borrow both session stores for one atomic request pipeline.
    pub fn stores_mut(&mut self) -> (&mut SnapshotStore, &mut RegisterStore) {
        (&mut self.snapshots, &mut self.registers)
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    fn clear_stores(&mut self) {
        self.snapshots.clear();
        *self.registers_mut() = RegisterStore::new();
    }
}

/// Keep each condition variable beside the only mutex it may ever wait on.
/// A registry-wide condition variable cannot drain multiple session mutexes:
/// `std::sync::Condvar` permanently binds to the first mutex it observes.
#[derive(Debug)]
struct BindingSlot {
    binding: Mutex<HashlineBinding>,
    drain: Condvar,
}

impl BindingSlot {
    fn new(binding: HashlineBinding) -> Self {
        Self {
            binding: Mutex::new(binding),
            drain: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashlineBinding> {
        self.binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn drain_in_flight(&self) {
        let mut binding = self.lock();
        while binding.in_flight > 0 {
            binding = self
                .drain
                .wait(binding)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn release_guard(&self) {
        {
            let mut binding = self.lock();
            binding.in_flight = binding.in_flight.saturating_sub(1);
        }
        self.drain.notify_all();
    }
}

/// Shared handle to an installed binding. Capture one per request.
#[derive(Clone, Debug)]
pub struct BindingHandle {
    inner: Arc<BindingSlot>,
}

impl BindingHandle {
    pub fn with_binding<R>(&self, f: impl FnOnce(&HashlineBinding) -> R) -> R {
        let guard = self.inner.lock();
        f(&guard)
    }

    pub fn with_binding_mut<R>(&self, f: impl FnOnce(&mut HashlineBinding) -> R) -> R {
        let mut guard = self.inner.lock();
        f(&mut guard)
    }

    pub fn effective(&self) -> bool {
        self.with_binding(|b| b.effective())
    }

    pub fn session_key(&self) -> SessionKey {
        self.with_binding(|b| b.key().clone())
    }
}

/// RAII guard that keeps a binding alive for one request and participates in
/// the rebind drain refcount.
pub struct BindingGuard {
    handle: BindingHandle,
}

impl BindingGuard {
    pub fn handle(&self) -> &BindingHandle {
        &self.handle
    }

    pub fn effective(&self) -> bool {
        self.handle.effective()
    }

    pub fn with_binding<R>(&self, f: impl FnOnce(&HashlineBinding) -> R) -> R {
        self.handle.with_binding(f)
    }

    pub fn with_binding_mut<R>(&self, f: impl FnOnce(&mut HashlineBinding) -> R) -> R {
        self.handle.with_binding_mut(f)
    }
}

impl Drop for BindingGuard {
    fn drop(&mut self) {
        self.handle.inner.release_guard();
    }
}

struct BindingRegistryInner {
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    bindings: HashMap<SessionKey, Arc<BindingSlot>>,
    lease_holds: HashMap<SessionKey, LeaseHold>,
    /// Leases whose project has closed. A call still running at that moment
    /// can bind its session afterwards; it must not hold the session, because
    /// nothing would release that hold again.
    released_leases: HashSet<String>,
}

/// The open host registrations a session's calls came from. They all use one
/// edit format, and the session keeps it while at least one of them is open.
struct LeaseHold {
    format: EditFormat,
    leases: HashSet<String>,
}

/// A call carried another edit format than the one its live session uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditFormatConflict {
    pub registered: EditFormat,
    pub requested: EditFormat,
}

/// Process-wide (or test-local) registry of session hashline bindings.
pub struct BindingRegistry {
    inner: Arc<BindingRegistryInner>,
}

impl Default for BindingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl BindingRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BindingRegistryInner {
                state: Mutex::new(RegistryState::default()),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Atomically install or replace the binding for one session.
    ///
    /// Same-effective re-registration preserves snapshot and register stores.
    /// Effective-value changes drain in-flight guards, clear stores, then install.
    /// Failed callers must not call this with a partial request — the install is
    /// all-or-nothing once invoked.
    pub fn register(
        &self,
        root: impl AsRef<Path>,
        session_id: impl Into<String>,
        request: RegistrationRequest,
    ) -> RegistrationOutcome {
        let key = SessionKey::new(root.as_ref().to_path_buf(), session_id.into());
        self.register_key(key, request, || {})
    }

    /// Bind a session to the edit format of the host registration (lease) its
    /// call came from.
    ///
    /// The lease decides alone: the root's config may have changed since the
    /// host showed the model its tools, and the shown tools don't change with
    /// it. `configured_enabled` only tells whether a standard registration is a
    /// downgrade worth reporting. While a lease that used the session is open,
    /// a call with the other format is refused and changes nothing.
    pub fn register_for_lease(
        &self,
        root: impl AsRef<Path>,
        session_id: impl Into<String>,
        registration: &EditRegistration,
        configured_enabled: bool,
    ) -> Result<RegistrationOutcome, EditFormatConflict> {
        let key = SessionKey::new(root.as_ref().to_path_buf(), session_id.into());
        let mut state = self.lock();
        if let Some(hold) = state.lease_holds.get(&key) {
            if hold.format != registration.format {
                return Err(EditFormatConflict {
                    registered: hold.format,
                    requested: registration.format,
                });
            }
        }
        let hashline = registration.format == EditFormat::Hashline;
        let outcome = Self::install(
            &mut state,
            key.clone(),
            RegistrationRequest {
                configured_enabled: configured_enabled || hashline,
                edit_slot_survives: hashline,
                read_slot_survives: true,
            },
            || {},
        );
        if !state.released_leases.contains(&registration.lease) {
            state
                .lease_holds
                .entry(key)
                .or_insert_with(|| LeaseHold {
                    format: registration.format,
                    leases: HashSet::new(),
                })
                .leases
                .insert(registration.lease.clone());
        }
        Ok(outcome)
    }

    /// Forget a closed host registration and return how many sessions it held.
    /// A session no other open registration holds keeps its tags, and its next
    /// call may bring either format.
    pub fn release_lease(&self, lease: &str) -> usize {
        let mut state = self.lock();
        state.released_leases.insert(lease.to_string());
        let mut released = 0;
        state.lease_holds.retain(|_, hold| {
            released += usize::from(hold.leases.remove(lease));
            !hold.leases.is_empty()
        });
        released
    }

    fn register_key(
        &self,
        key: SessionKey,
        request: RegistrationRequest,
        after_existing_read: impl FnOnce(),
    ) -> RegistrationOutcome {
        Self::install(&mut self.lock(), key, request, after_existing_read)
    }

    /// Install under the caller's registry lock, which serializes the
    /// existing-value read, comparison, and binding update. A guard may finish
    /// while this lock is held because guard release only takes the binding
    /// lock and signals the drain condition variable.
    fn install(
        state: &mut RegistryState,
        key: SessionKey,
        request: RegistrationRequest,
        after_existing_read: impl FnOnce(),
    ) -> RegistrationOutcome {
        let effective = request.effective();
        let downgrade = request.downgrade_warning();

        let existing = state.bindings.get(&key).cloned();
        let previous_effective = existing.as_ref().map(|binding| binding.lock().effective());
        after_existing_read();

        let (stores_cleared, stores_preserved) = if let Some(existing) = existing {
            if previous_effective != Some(effective) {
                existing.drain_in_flight();
                {
                    let mut binding = existing.lock();
                    binding.configured_enabled = request.configured_enabled;
                    binding.edit_slot_survives = request.edit_slot_survives;
                    binding.read_slot_survives = request.read_slot_survives;
                    binding.effective = effective;
                    binding.clear_stores();
                }
                state.bindings.insert(key, existing);
                (true, false)
            } else {
                {
                    let mut binding = existing.lock();
                    binding.configured_enabled = request.configured_enabled;
                    binding.edit_slot_survives = request.edit_slot_survives;
                    binding.read_slot_survives = request.read_slot_survives;
                    // effective unchanged; stores preserved.
                }
                state.bindings.insert(key, existing);
                (false, true)
            }
        } else {
            let binding = Arc::new(BindingSlot::new(HashlineBinding::new(key.clone(), request)));
            state.bindings.insert(key, binding);
            (false, false)
        };

        RegistrationOutcome {
            configured_enabled: request.configured_enabled,
            edit_slot_survives: request.edit_slot_survives,
            read_slot_survives: request.read_slot_survives,
            effective,
            downgrade,
            stores_cleared,
            stores_preserved,
        }
    }

    /// Capture the installed binding for one request. Unregistered sessions
    /// yield `None` and must behave as effective-off.
    pub fn capture(
        &self,
        root: impl AsRef<Path>,
        session_id: impl Into<String>,
    ) -> Option<BindingGuard> {
        let key = SessionKey::new(root.as_ref().to_path_buf(), session_id.into());
        let handle = {
            let state = self.lock();
            let arc = state.bindings.get(&key)?.clone();
            {
                let mut binding = arc.lock();
                binding.in_flight = binding.in_flight.saturating_add(1);
            }
            BindingHandle { inner: arc }
        };
        Some(BindingGuard { handle })
    }

    /// Look up without incrementing the in-flight refcount (diagnostics only).
    pub fn peek(
        &self,
        root: impl AsRef<Path>,
        session_id: impl Into<String>,
    ) -> Option<BindingHandle> {
        let key = SessionKey::new(root.as_ref().to_path_buf(), session_id.into());
        let state = self.lock();
        state
            .bindings
            .get(&key)
            .map(|arc| BindingHandle { inner: arc.clone() })
    }

    /// Remove one session binding (teardown / restart). In-flight guards drain first.
    pub fn teardown(&self, root: impl AsRef<Path>, session_id: impl Into<String>) -> bool {
        let key = SessionKey::new(root.as_ref().to_path_buf(), session_id.into());
        let existing = {
            let mut state = self.lock();
            state.lease_holds.remove(&key);
            state.bindings.remove(&key)
        };
        let Some(existing) = existing else {
            return false;
        };

        // Remove the slot before waiting so no new request can capture the
        // binding while teardown is draining its existing guards. A concurrent
        // registration may install a new slot without being removed afterward.
        existing.drain_in_flight();
        true
    }

    /// Number of installed bindings (test/diagnostics).
    pub fn len(&self) -> usize {
        self.lock().bindings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Effective mode for a request: unregistered sessions are always off.
pub fn effective_for_capture(guard: Option<&BindingGuard>) -> bool {
    guard.map(|g| g.effective()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashline::scan::scan_bytes;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn draining_two_sessions_uses_each_sessions_mutex_partner() {
        let registry = BindingRegistry::new();
        let root = Path::new("/tmp/hashline-condvar-partners");
        registry.register(
            root,
            "first",
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        registry.register(
            root,
            "second",
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        let first = registry.peek(root, "first").expect("first binding");
        let second = registry.peek(root, "second").expect("second binding");

        for handle in [&first, &second] {
            let guard = handle.inner.lock();
            let (_guard, timeout) = handle
                .inner
                .drain
                .wait_timeout(guard, Duration::from_millis(1))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(timeout.timed_out());
        }
    }

    fn registration(lease: &str, format: EditFormat) -> EditRegistration {
        EditRegistration {
            lease: lease.into(),
            format,
        }
    }

    #[test]
    fn a_session_keeps_its_edit_format_until_every_lease_it_used_is_released() {
        use EditFormat::{Hashline, Standard};
        let registry = BindingRegistry::new();
        let root = Path::new("/tmp/hashline-leases");
        let bind = |lease, format| {
            registry.register_for_lease(root, "session", &registration(lease, format), false)
        };

        // The root's config says standard, but the lease shows the model hashline.
        assert!(bind("first", Hashline).unwrap().effective);
        assert!(bind("first", Hashline).unwrap().stores_preserved);
        assert!(bind("second", Hashline).unwrap().stores_preserved);

        let conflict = EditFormatConflict {
            registered: Hashline,
            requested: Standard,
        };
        assert_eq!(bind("third", Standard), Err(conflict));
        assert!(registry.peek(root, "session").unwrap().effective());

        assert_eq!(registry.release_lease("first"), 1);
        assert_eq!(bind("third", Standard), Err(conflict));
        assert_eq!(registry.release_lease("second"), 1);
        assert!(bind("third", Standard).unwrap().stores_cleared);
        assert!(!registry.peek(root, "session").unwrap().effective());
    }

    #[test]
    fn a_call_that_outlives_its_lease_does_not_hold_the_session() {
        let registry = BindingRegistry::new();
        let root = Path::new("/tmp/hashline-late-lease");
        assert_eq!(registry.release_lease("closed"), 0);
        for (lease, format) in [
            ("closed", EditFormat::Hashline),
            ("open", EditFormat::Standard),
        ] {
            registry
                .register_for_lease(root, "session", &registration(lease, format), false)
                .expect("a closed lease must not block an open one");
        }
        assert!(!registry.peek(root, "session").unwrap().effective());
    }

    #[test]
    fn only_a_standard_lease_under_a_hashline_config_is_a_downgrade() {
        let registry = BindingRegistry::new();
        let root = Path::new("/tmp/hashline-lease-downgrade");
        for (session, format, configured, downgraded) in [
            ("a", EditFormat::Standard, true, true),
            ("b", EditFormat::Standard, false, false),
            ("c", EditFormat::Hashline, true, false),
        ] {
            let outcome = registry
                .register_for_lease(root, session, &registration("lease", format), configured)
                .unwrap();
            assert_eq!(outcome.downgrade.is_some(), downgraded, "{session}");
        }
    }

    #[test]
    fn teardown_without_a_binding_returns_immediately() {
        let registry = BindingRegistry::new();
        assert!(!registry.teardown("/tmp/hashline-no-binding", "missing"));
    }

    #[test]
    fn teardown_notifies_each_session_through_its_own_slot() {
        let registry = Arc::new(BindingRegistry::new());
        let root = Path::new("/tmp/hashline-session-drains");
        for session in ["first", "second"] {
            registry.register(
                root,
                session,
                RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                },
            );
        }
        let first_guard = registry.capture(root, "first").expect("first guard");
        let second_guard = registry.capture(root, "second").expect("second guard");

        let (done_tx, done_rx) = mpsc::channel();
        let first_registry = Arc::clone(&registry);
        let first_done_tx = done_tx.clone();
        let first_root = root.to_path_buf();
        let first_teardown = thread::spawn(move || {
            assert!(first_registry.teardown(&first_root, "first"));
            first_done_tx.send("first").expect("signal first teardown");
        });
        let second_registry = Arc::clone(&registry);
        let second_root = root.to_path_buf();
        let second_teardown = thread::spawn(move || {
            assert!(second_registry.teardown(&second_root, "second"));
            done_tx.send("second").expect("signal second teardown");
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while (registry.peek(root, "first").is_some() || registry.peek(root, "second").is_some())
            && std::time::Instant::now() < deadline
        {
            thread::yield_now();
        }
        assert!(registry.peek(root, "first").is_none());
        assert!(registry.peek(root, "second").is_none());

        drop(second_guard);
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("second teardown completes"),
            "second"
        );
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout)
        ));

        drop(first_guard);
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("first teardown completes"),
            "first"
        );
        first_teardown.join().expect("first teardown thread");
        second_teardown.join().expect("second teardown thread");
    }

    #[test]
    fn concurrent_same_session_registration_serializes_read_compare_write() {
        let registry = Arc::new(BindingRegistry::new());
        let key = SessionKey::new("/tmp/hashline-register-race", "shared-session");
        registry.register(
            &key.root,
            key.session_id.clone(),
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        registry
            .peek(&key.root, key.session_id.clone())
            .expect("initial binding")
            .with_binding_mut(|binding| {
                binding
                    .snapshots_mut()
                    .publish("race.rs", scan_bytes(b"before race\n"));
            });

        let (first_read_tx, first_read_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let first_registry = Arc::clone(&registry);
        let first_key = key.clone();
        let first = thread::spawn(move || {
            first_registry.register_key(
                first_key,
                RegistrationRequest {
                    configured_enabled: false,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                },
                || {
                    first_read_tx.send(()).expect("signal first read");
                    release_first_rx.recv().expect("release first registration");
                },
            )
        });

        first_read_rx
            .recv()
            .expect("first registration read existing binding");
        let (second_started_tx, second_started_rx) = mpsc::channel();
        let (second_read_tx, second_read_rx) = mpsc::channel();
        let (second_done_tx, second_done_rx) = mpsc::channel();
        let second_registry = Arc::clone(&registry);
        let second_key = key.clone();
        let second = thread::spawn(move || {
            second_started_tx.send(()).expect("signal second start");
            let outcome = second_registry.register_key(
                second_key,
                RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: false,
                    read_slot_survives: true,
                },
                || second_read_tx.send(()).expect("signal second read"),
            );
            second_done_tx.send(outcome).expect("send second outcome");
        });

        second_started_rx
            .recv()
            .expect("second registration started");
        assert!(matches!(
            second_read_rx.recv_timeout(Duration::from_secs(1)),
            Err(RecvTimeoutError::Timeout)
        ));
        release_first_tx
            .send(())
            .expect("release first registration");

        let first_outcome = first.join().expect("first registration");
        let second_outcome = second_done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("second registration completes after first");
        second.join().expect("second registration");

        assert!(first_outcome.stores_cleared);
        assert!(second_outcome.stores_preserved);
        let final_binding = registry
            .peek(&key.root, key.session_id)
            .expect("final binding");
        final_binding.with_binding(|binding| {
            assert!(binding.configured_enabled());
            assert!(!binding.edit_slot_survives());
            assert!(!binding.effective());
            assert!(binding.snapshots().is_empty());
        });
    }
}
