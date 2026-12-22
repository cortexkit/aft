use std::time::Duration;

use futures_util::FutureExt;
use subc_client_rs::{CatalogSubscription, SubcConsumer};
use tokio::time::{self, Instant};

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// A feed of change notifications, owned by one consumer transport epoch.
#[derive(Default)]
pub(super) struct CatalogWatch {
    stream: Option<CatalogSubscription>,
    latest: u64,
    retry_at: Option<Instant>,
}

impl CatalogWatch {
    pub(super) async fn start_if_supported(&mut self, client: &SubcConsumer, ops: &[String]) {
        if self.stream.is_some()
            || self.retry_at.is_some_and(|at| Instant::now() < at)
            || !ops.iter().any(|op| op == "catalog.watch")
        {
            return;
        }

        // The initial event covers changes that landed between the list and
        // the watch. Without that event, publish from the list but don't cache.
        let opened = time::timeout(OPEN_TIMEOUT, async {
            let mut stream = client.catalog_watch().await.ok()?;
            let initial = stream.next().await.ok()??;
            Some((stream, initial.generation))
        })
        .await;
        if let Ok(Some((stream, generation))) = opened {
            self.latest = self.latest.max(generation);
            self.stream = Some(stream);
            self.retry_at = None;
        } else {
            self.retry_at = Some(Instant::now() + RETRY_DELAY);
        }
    }

    pub(super) fn drain(&mut self) {
        while let Some(stream) = &mut self.stream {
            // A spent Tokio budget must not hide an already queued event.
            match tokio::task::unconstrained(stream.next()).now_or_never() {
                Some(Ok(Some(event))) => self.latest = self.latest.max(event.generation),
                None => break,
                Some(Ok(None) | Err(_)) => {
                    self.stream = None;
                    self.retry_at = Some(Instant::now() + RETRY_DELAY);
                }
            }
        }
    }

    pub(super) fn newer_than(&self, generation: u64) -> bool {
        self.latest > generation
    }

    pub(super) fn covers(&self, generation: u64) -> bool {
        self.stream.is_some() && !self.newer_than(generation)
    }
}
