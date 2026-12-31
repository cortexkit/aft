//! The epoch a notice's scope is live under now.
//!
//! A task keeps the scope epoch it was started under. When the scope's owner
//! changes the scope while the task runs, the daemon gives the scope a higher
//! epoch and refuses every route that names the old one with `scope_ended`,
//! although the session that waits for the notice still exists.

use super::*;
use readiness::{ControlError, DaemonControl};
use std::sync::Weak;
use subc_protocol::scope::ScopeStatus;
use subc_protocol::session::ModuleControlResponseToModule;

static CONTROL: std::sync::RwLock<Weak<DaemonControl>> = std::sync::RwLock::new(Weak::new());

/// Notices ask over the module's own daemon connection. A reconnect replaces it.
pub(in crate::subc) fn install(control: &Arc<DaemonControl>) {
    *CONTROL
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(control);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Current {
    /// The scope lives on under this higher epoch.
    Moved(u64),
    /// The scope itself is gone, so nobody is left to notify.
    Ended,
    /// The daemon gave no usable answer. The notice must be tried again.
    Unknown(String),
}

/// Ask the daemon about a scope whose route it just refused as ended.
pub(super) async fn after_refusal(refused: &ScopeSelector) -> Current {
    let Some(epoch) = refused.scope_epoch else {
        return Current::Unknown("the refused scope names no epoch".into());
    };
    let control = CONTROL
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade();
    let Some(control) = control else {
        return Current::Unknown("no daemon connection to ask".into());
    };
    let key = (
        principal_id(&Some(refused.owner.clone())),
        refused.scope_ref.clone(),
        epoch,
    );
    shared(key, async {
        judge(
            epoch,
            &control
                .describe_scope(&refused.owner, &refused.scope_ref)
                .await,
        )
    })
    .await
}

fn judge(refused: u64, reply: &Result<ModuleControlResponseToModule, ControlError>) -> Current {
    match reply {
        Err(error) => Current::Unknown(error.to_string()),
        Ok(answer) if scope_describe::describe_owner_unconfigured(answer) => {
            Current::Unknown("the scope's owner is not configured".into())
        }
        Ok(answer) if scope_describe::describe_answer_ends_scope(answer) => Current::Ended,
        Ok(ModuleControlResponseToModule::ScopeDescribe {
            status: ScopeStatus::Live,
            scope_epoch: Some(epoch),
            ..
        }) if *epoch > refused => Current::Moved(*epoch),
        Ok(answer) => Current::Unknown(format!("no higher live epoch: {answer:?}")),
    }
}

type Key = (Option<String>, String, u64);
type Lookup = tokio::sync::Mutex<Option<Current>>;

/// Many tasks of one scope can end together. Those refused while a lookup for
/// the same scope and epoch runs wait for its answer instead of each asking.
async fn shared(key: Key, ask: impl std::future::Future<Output = Current>) -> Current {
    static LOOKUPS: std::sync::LazyLock<StdMutex<HashMap<Key, Weak<Lookup>>>> =
        std::sync::LazyLock::new(Default::default);
    let lookup = {
        let mut lookups = LOOKUPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lookups.retain(|_, lookup| lookup.strong_count() > 0);
        match lookups.get(&key).and_then(Weak::upgrade) {
            Some(running) => running,
            None => {
                let lookup = Arc::new(Lookup::default());
                lookups.insert(key, Arc::downgrade(&lookup));
                lookup
            }
        }
    };
    // If the notice that asked gives up, its lock opens without an answer and
    // the next one waiting asks instead.
    let mut answer = lookup.lock().await;
    if answer.is_none() {
        *answer = Some(ask.await);
    }
    answer.clone().expect("the lookup was just answered")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(
        status: ScopeStatus,
        scope_epoch: Option<u64>,
        owner_synced: bool,
        owner_configured: bool,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        Ok(ModuleControlResponseToModule::ScopeDescribe {
            status,
            scope_epoch,
            daemon_incarnation: "test-daemon".into(),
            owner_synced,
            owner_configured,
            scope: None,
        })
    }

    #[test]
    fn only_a_confirmed_end_is_final_and_only_a_higher_live_epoch_is_used() {
        use ScopeStatus::{Ended, Live, NotLive};
        assert_eq!(
            judge(7, &answer(Live, Some(8), true, true)),
            Current::Moved(8)
        );
        for ended in [
            answer(Ended, None, true, true),
            answer(NotLive, None, true, true),
        ] {
            assert_eq!(judge(7, &ended), Current::Ended, "{ended:?}");
        }
        for unknown in [
            answer(Live, Some(7), true, true),
            answer(Live, Some(6), true, true),
            answer(Live, Some(8), true, false),
            answer(NotLive, None, false, true),
            answer(NotLive, None, true, false),
            answer(Ended, None, true, false),
            Err(ControlError::Timeout),
            Err(ControlError::ConnectionClosed),
            Err(ControlError::Refused {
                code: "busy".into(),
                message: "try again".into(),
                detail: None,
            }),
        ] {
            assert!(
                matches!(judge(7, &unknown), Current::Unknown(_)),
                "{unknown:?}"
            );
        }
    }

    #[tokio::test]
    async fn notices_refused_together_share_one_lookup() {
        let key = |epoch| (Some("reserved:owner".into()), "shared-lookup".into(), epoch);
        let asked = AtomicU64::new(0);
        let (release, gate) = tokio::sync::watch::channel(false);
        let ask = |epoch| {
            let (mut gate, asked) = (gate.clone(), &asked);
            async move {
                asked.fetch_add(1, Ordering::SeqCst);
                gate.wait_for(|open| *open).await.unwrap();
                Current::Moved(epoch)
            }
        };
        let answers = tokio::join!(
            shared(key(7), ask(9)),
            shared(key(7), ask(9)),
            shared(key(8), ask(9)),
            async {
                tokio::task::yield_now().await;
                release.send_replace(true);
            }
        );
        assert_eq!(
            (answers.0, answers.1, answers.2),
            (Current::Moved(9), Current::Moved(9), Current::Moved(9))
        );
        assert_eq!(asked.load(Ordering::SeqCst), 2, "one lookup for each epoch");
        // A finished lookup is not kept: a later refusal asks again.
        shared(key(7), ask(10)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_dropped_lookup_leaves_the_next_waiter_to_ask() {
        let key = || (Some("reserved:owner".into()), "dropped-lookup".into(), 7);
        let first = shared(key(), std::future::pending());
        let second = shared(key(), async { Current::Moved(8) });
        tokio::pin!(second);
        {
            tokio::pin!(first);
            tokio::select! {
                biased;
                _ = &mut first => unreachable!("the first lookup never answers"),
                _ = &mut second => unreachable!("the second waits for the first"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert_eq!(second.await, Current::Moved(8));
    }
}
