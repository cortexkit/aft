use super::queue::{Ask, GrantContext, SudoOptions};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::sync::Arc;

/// Authority supplied by the daemon before the shell's launch facts exist.
pub struct CallApproval {
    pub ask: Ask,
    pub sudo: SudoOptions,
    pub grants: Arc<GrantContext>,
}

#[derive(Clone)]
pub(crate) enum CallDoor {
    Queued(Arc<CallApproval>),
    #[cfg(feature = "test-support")]
    Test(super::Decision),
}

thread_local! {
    static CALL: RefCell<Option<(CallDoor, EnvironmentOrigin)>> = const { RefCell::new(None) };
}

impl CallDoor {
    pub(crate) fn current() -> Option<Self> {
        CALL.with(|slot| slot.borrow().as_ref().map(|(door, _)| door.clone()))
    }
}

#[derive(Clone, Default)]
pub(crate) struct EnvironmentOrigin {
    pub user: HashMap<String, String>,
    pub call: BTreeSet<OsString>,
}

impl EnvironmentOrigin {
    pub(crate) fn current() -> Option<Self> {
        CALL.with(|slot| slot.borrow().as_ref().map(|(_, origin)| origin.clone()))
    }

    pub(crate) fn note_provider(before: &HashMap<String, String>, after: &HashMap<String, String>) {
        CALL.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some((_, origin)) = slot.as_mut() {
                origin.call.extend(after.iter().filter_map(|(name, value)| {
                    (before.get(name) != Some(value)).then(|| OsString::from(name))
                }));
            }
        });
    }
}

/// Keep the request's names before values from configured tiers are merged in.
pub fn note_environment(
    request: &HashMap<String, String>,
    applied: &[aft_base::config_resolve::ConfiguredBashEnv],
) {
    use aft_base::bash_env::BashEnvTier;

    CALL.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some((_, origin)) = slot.as_mut() else {
            return;
        };
        origin.call = request.keys().map(OsString::from).collect();
        for configured in applied {
            match configured.tier {
                BashEnvTier::User => origin.user.extend(configured.names.clone()),
                BashEnvTier::Project => origin
                    .call
                    .extend(configured.names.keys().map(OsString::from)),
            }
        }
    });
}

#[must_use]
pub struct Scope(Option<(CallDoor, EnvironmentOrigin)>);

impl Drop for Scope {
    fn drop(&mut self) {
        CALL.with(|slot| slot.replace(self.0.take()));
    }
}

pub fn scope(approval: Option<CallApproval>) -> Scope {
    enter(approval.map(|approval| CallDoor::Queued(Arc::new(approval))))
}

fn enter(door: Option<CallDoor>) -> Scope {
    Scope(CALL.with(|slot| slot.replace(door.map(|door| (door, EnvironmentOrigin::default())))))
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn with_decision_for_test<T>(decision: Option<super::Decision>, run: impl FnOnce() -> T) -> T {
    let _scope = enter(decision.map(CallDoor::Test));
    run()
}
