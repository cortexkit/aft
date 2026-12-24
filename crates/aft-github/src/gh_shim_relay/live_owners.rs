//! When the daemon asks Service Connections who owns each repository.
//!
//! Whether it decides ownership is read from the capabilities in the
//! `role.describe` answers the relay already gets. The list is read when that
//! capability appears, when Service Connections comes back or its catalog entry
//! changes, and when a binding read before a shell start or a write contradicts
//! the last list. A shell start also asks for a description again when the last
//! one failed, or when nothing is known since this process started. There is no
//! timer.

use super::*;
use crate::gh_shim::live_owners::{LiveOwners, Observed, OwnerList, OwnerView, CAPABILITY};
use std::sync::atomic::{AtomicBool, Ordering};
use subc_client_rs::{CallOptions, SubcConsumer};

const LIST_ACTION: &str = "github.bindings.list";
/// A shell start has 6 s for its binding read (up to 4 s) and this read. A
/// write has 9.75 s for the same two reads and its scope checks.
const LIST_READ_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Left after the list read for the work that follows it in the same budget.
const LIST_READ_MARGIN: Duration = Duration::from_millis(250);

/// What a `role.describe` answer leads to besides the mode itself.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum AfterDescribe {
    /// Service Connections is new or was away: its list may have changed.
    ReadList,
    /// Every GitHub read asks for a description, so only a
    /// capability that appears for the first time counts.
    ReadListIfMissing,
}

/// The exact request Service Connections documents for its list. It costs no
/// GitHub call. It must reach the service unchanged, so it takes neither the
/// bulk form nor the extra `action_digest` field of other `github_read` calls.
fn list_call() -> Value {
    json!({"arguments": {"action": LIST_ACTION}, "name": "github_read"})
}

/// Apply one `role.describe` answer to the mode, and read the list when it is
/// needed. `None` means that no answer came.
pub(super) async fn described(
    owners: &LiveOwners,
    consumer: &SubcConsumer,
    number: u64,
    description: Option<&Value>,
    after: AfterDescribe,
) {
    let deadline = tokio::time::Instant::now() + RELAY_CALL_TIMEOUT;
    described_within(owners, consumer, number, description, after, deadline).await;
}

async fn described_within(
    owners: &LiveOwners,
    consumer: &SubcConsumer,
    number: u64,
    description: Option<&Value>,
    after: AfterDescribe,
    deadline: tokio::time::Instant,
) {
    // An error comes from the transport, the facade or a starting module. It
    // says nothing about capabilities, so the mode stays as it was last known.
    let Some(description) = description.filter(|answer| !is_error(answer)) else {
        owners.describe_failed(number);
        return;
    };
    let offered = capabilities::advertises(description, CAPABILITY);
    if !owners.described(number, offered) {
        return;
    }
    if after == AfterDescribe::ReadList || !owners.has_list() {
        read_list(owners, consumer, deadline, None).await;
    }
}

fn is_error(answer: &Value) -> bool {
    !answer.is_object() || answer["isError"] == true || !facade_reply(answer)["error"].is_null()
}

/// Read the list once. With `observed`, skip the read when another caller
/// already fetched a list that agrees with it.
async fn read_list(
    owners: &LiveOwners,
    consumer: &SubcConsumer,
    deadline: tokio::time::Instant,
    observed: Option<&Observed>,
) {
    let Ok(_reading) = tokio::time::timeout_at(deadline, owners.reading.lock()).await else {
        return;
    };
    if observed.is_some_and(|observed| !owners.needs_list(observed)) {
        return;
    }
    let started = owners.read_started();
    let outcome = match tokio::time::timeout_at(deadline, request_list(consumer)).await {
        Ok(Ok(reply)) => OwnerList::from_reply(&reply).map_err(str::to_string),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("no answer in time".to_string()),
    };
    let read = outcome.is_ok();
    owners.list_read(started, outcome);
    if let Some(observed) = observed.filter(|_| read) {
        owners.settle(observed);
    }
}

async fn request_list(consumer: &SubcConsumer) -> Result<Value, String> {
    let body = serde_json::to_vec(&list_call()).map_err(|error| error.to_string())?;
    let bytes = capabilities::request_on_own_route(
        consumer,
        "live-owners",
        body,
        CallOptions {
            timeout: RELAY_CALL_TIMEOUT,
            route_retry_deadline: PRE_SEND_ROUTE_RETRY_TIMEOUT,
            ..CallOptions::default()
        },
    )
    .await?;
    capabilities::description(bytes)
}

/// Follow the daemon's catalog on this connection, so a restarted or updated
/// Service Connections is described and read again without a timer.
///
/// `resumed` means an earlier watch of this connection ended, so a change may
/// have been missed and the first event counts as one.
async fn follow_catalog(
    owners: Arc<LiveOwners>,
    consumer: std::sync::Weak<SubcConsumer>,
    opened: Arc<AtomicBool>,
    resumed: bool,
) {
    // Holding the consumer while waiting would keep a dropped connection open.
    let Some(client) = consumer.upgrade() else {
        return;
    };
    let watch = client.catalog_watch().await;
    drop(client);
    let Ok(mut watch) = watch else { return };
    let mut last = resumed.then_some(None);
    while let Ok(Some(_)) = watch.next().await {
        opened.store(true, Ordering::Relaxed);
        let Some(client) = consumer.upgrade() else {
            return;
        };
        let Ok(catalog) = client.catalog_list().await else {
            continue;
        };
        let entry = catalog
            .modules
            .into_iter()
            .find(|entry| entry.module_id == PLEXUS_MODULE_ID);
        let running = entry.as_ref().is_some_and(|entry| entry.is_running());
        // The first event only reports the current catalog.
        let changed = last
            .replace(entry.clone())
            .is_some_and(|last| last != entry);
        if changed && running {
            let number = owners.describe_started();
            let answer = capabilities::describe(&client, capabilities::CATALOG_WATCH_SESSION).await;
            described(
                &owners,
                &client,
                number,
                answer.as_ref().ok(),
                AfterDescribe::ReadList,
            )
            .await;
        }
    }
}

/// The catalog watch of the relay's current connection.
#[derive(Default)]
pub(super) struct CatalogWatch(std::sync::Mutex<Option<Watching>>);

struct Watching {
    task: tokio::task::JoinHandle<()>,
    opened: Arc<AtomicBool>,
}

impl CatalogWatch {
    /// Follow a new connection, ending the watch of the one it replaces.
    pub(super) fn follow(&self, owners: &Arc<LiveOwners>, consumer: &Arc<SubcConsumer>) {
        self.start(owners, consumer, false);
    }

    /// The client reconnects a lost connection by itself, which ends its watch.
    /// The next relay call starts it again. A daemon that never served a watch
    /// is not asked twice.
    pub(super) fn resume(&self, owners: &Arc<LiveOwners>, consumer: &Arc<SubcConsumer>) {
        let ended = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|watching| {
                watching.task.is_finished() && watching.opened.load(Ordering::Relaxed)
            });
        if ended {
            self.start(owners, consumer, true);
        }
    }

    fn start(&self, owners: &Arc<LiveOwners>, consumer: &Arc<SubcConsumer>, resumed: bool) {
        let opened = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(follow_catalog(
            Arc::clone(owners),
            Arc::downgrade(consumer),
            Arc::clone(&opened),
            resumed,
        ));
        let previous = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(Watching { task, opened });
        if let Some(previous) = previous {
            previous.task.abort();
        }
    }
}

impl Drop for CatalogWatch {
    fn drop(&mut self) {
        let current = self
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(watching) = current.take() {
            watching.task.abort();
        }
    }
}

impl GhRelay {
    /// Before a shell starts, ask for a description again when the last one
    /// failed. Nothing else would ask until Service Connections or the
    /// connection to it changes. Usually nothing is sent.
    pub(crate) async fn describe_again(&self, budget: tokio::time::Instant) {
        self.describe_if(budget, LiveOwners::describe_again).await;
    }

    /// The same where nothing else asks: no signed list made AFT connect to
    /// Service Connections, or the session has no agent.
    pub(crate) async fn describe_first(&self, budget: tokio::time::Instant) {
        self.describe_if(budget, LiveOwners::describe_first).await;
    }

    async fn describe_if(
        &self,
        budget: tokio::time::Instant,
        due: impl FnOnce(&LiveOwners, std::time::Instant) -> bool,
    ) {
        let owners = &self.transport.live_owners;
        let now = tokio::time::Instant::now();
        let latest = budget - LIST_READ_MARGIN;
        if latest <= now || !due(owners, std::time::Instant::now()) {
            return;
        }
        let number = owners.describe_started();
        let answer = tokio::time::timeout_at((now + LIST_READ_TIMEOUT).min(latest), async {
            let consumer = self.transport.consumer().await.ok()?;
            let answer = capabilities::describe(&consumer, capabilities::SHELL_START_SESSION).await;
            Some((consumer, answer.ok()?))
        })
        .await;
        let Ok(Some((consumer, description))) = answer else {
            owners.describe_failed(number);
            return;
        };
        described_within(
            owners,
            &consumer,
            number,
            Some(&description),
            AfterDescribe::ReadList,
            (tokio::time::Instant::now() + LIST_READ_TIMEOUT).min(latest),
        )
        .await;
    }

    /// Bring the owners up to date with a binding reply before a shell starts
    /// or a write is decided. When the two agree, nothing is sent.
    pub(crate) async fn refresh_owners(&self, observed: &Observed, budget: tokio::time::Instant) {
        let owners = &self.transport.live_owners;
        if owners.needs_list(observed) {
            let now = tokio::time::Instant::now();
            let deadline = (now + LIST_READ_TIMEOUT).min(budget - LIST_READ_MARGIN);
            if deadline > now {
                let consumer = tokio::time::timeout_at(deadline, self.transport.consumer()).await;
                if let Ok(Ok(consumer)) = consumer {
                    read_list(owners, &consumer, deadline, Some(observed)).await;
                }
            }
        }
        owners.restore_file();
    }
}

/// The reply for a refused bot write. When the refusal is about the bot, and
/// Service Connections lists the bot of that repository for another agent or as
/// one that AFT may not use, the message says so. The code and the reason stay.
pub(super) fn explain(
    redeemed: &crate::gh_shim_ticket::Redeemed,
    request: &Value,
    error: crate::gh_shim_speech::Refusal,
) -> RelayReply {
    let about_the_bot = matches!(
        error.reason.as_str(),
        "binding_unverifiable" | "binding_changed" | "repository_denied"
    );
    let mut reply = RelayReply::task_refused(error);
    let agent = redeemed
        .launch
        .as_ref()
        .and_then(|launch| launch.agent().ok());
    let repository = request["repository"].as_str().map(str::to_ascii_lowercase);
    let view = crate::gh_shim::live_owners::for_daemon().view();
    if let (true, Some(repository), OwnerView::Live(Some(list))) = (about_the_bot, repository, view)
    {
        let another = list
            .owner(&repository)
            .filter(|owner| Some(*owner) != agent);
        if let Some(reason) = list.unusable(&repository) {
            reply.data["message"] = json!(crate::gh_shim::live_owners::unusable_bot_text(reason));
        } else if let (Some(owner), true) = (another, agent.is_some()) {
            reply.data["message"] = json!(crate::gh_shim::live_owners::belongs_to_another(
                &repository,
                owner
            ));
        }
    }
    reply
}

#[cfg(test)]
#[path = "live_owners_tests.rs"]
mod tests;
