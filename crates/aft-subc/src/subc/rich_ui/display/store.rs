//! Database work for display delivery runs off the async executor and reply path.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use crate::context::App;
use crate::db::display_records;

/// Accepted wakes collected before they are written together.
const ACKNOWLEDGED_TOGETHER: usize = 64;
/// How long an accepted wake may wait for others. If AFT dies meanwhile, its
/// record stays for a day instead of ten minutes.
const ACKNOWLEDGED_WITHIN: Duration = Duration::from_secs(1);
/// How long a stopping AFT may wait for the database.
pub(super) const STOP_WAIT: Duration = Duration::from_millis(250);

/// Wakes that the bus accepted and the database doesn't show yet.
#[derive(Default)]
struct Accepted {
    /// When the bus accepted each wake, in Unix milliseconds.
    wakes: HashMap<String, i64>,
    /// When the oldest one started to wait.
    since: Option<Instant>,
    /// Set once AFT stops: nothing would write a collected one any more.
    stopped: bool,
}

pub(super) struct Store {
    app: Arc<App>,
    accepted: Arc<parking_lot::Mutex<Accepted>>,
    database: PathBuf,
    started_at_ms: i64,
    pending_notices: Arc<AtomicUsize>,
    deferred_notices: parking_lot::Mutex<HashMap<String, (Instant, Duration)>>,
}

impl Store {
    pub(super) fn new(app: Arc<App>, database: PathBuf) -> Self {
        Self {
            app,
            accepted: Default::default(),
            database,
            started_at_ms: display_records::now_ms(),
            pending_notices: Default::default(),
            deferred_notices: Default::default(),
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, &'static str> {
        run(self.app.clone(), self.database.clone(), action).await
    }

    pub(super) async fn persist(&self, id: String, bytes: Vec<u8>) -> Result<bool, &'static str> {
        let accepted = self.accepted.clone();
        self.run(move |conn| {
            let stored = display_records::persist(conn, &id, &bytes, display_records::now_ms())?;
            if stored {
                // The record now waits for a new wake. An older one must not
                // shorten that wait. Both happen while this job holds the
                // connection, so no write of collected wakes comes between.
                accepted.lock().wakes.remove(&id);
            }
            Ok(stored)
        })
        .await
    }

    pub(super) async fn stage(
        &self,
        batch: Vec<super::outbox::staging::Write>,
    ) -> Result<usize, &'static str> {
        let accepted = self.accepted.clone();
        let (app, database) = (self.app.clone(), self.database.clone());
        tokio::task::spawn_blocking(move || {
            let db = app.open_db(&database).map_err(|_| "display_store_open")?;
            let now = display_records::now_ms();
            let mut stored = 0;
            for (id, bytes) in batch {
                if !display_records::try_stage(&db, &id, &bytes, now, || {
                    accepted.lock().wakes.remove(&id);
                }) {
                    break;
                }
                stored += 1;
            }
            Ok(stored)
        })
        .await
        .map_err(|_| "display_store_worker")?
    }

    /// Note that the bus accepted a record's wake. It reaches the database
    /// together with others, at the latest after [`ACKNOWLEDGED_WITHIN`].
    pub(super) async fn acknowledged(&self, id: String) -> Result<(), &'static str> {
        let (first, due) = {
            let mut accepted = self.accepted.lock();
            // A pending notice is published again until the database shows its
            // wake as accepted.
            let at_once =
                accepted.stopped || id.starts_with(display_records::AWAITED_NOTICE_PREFIX);
            accepted.wakes.insert(id, display_records::now_ms());
            let first = accepted.since.is_none();
            let since = *accepted.since.get_or_insert_with(Instant::now);
            // The timer below ends with the runtime it was started on. After
            // that, the next wake writes the ones left behind.
            let due = at_once
                || accepted.wakes.len() >= ACKNOWLEDGED_TOGETHER
                || since.elapsed() >= ACKNOWLEDGED_WITHIN;
            (first, due)
        };
        if due {
            return self.write_accepted().await;
        }
        if first {
            let (app, database) = (self.app.clone(), self.database.clone());
            let accepted = self.accepted.clone();
            tokio::spawn(async move {
                tokio::time::sleep(ACKNOWLEDGED_WITHIN).await;
                if let Err(code) = run(app, database, |conn| write_accepted(conn, accepted)).await {
                    log::warn!("display wakes stay unacknowledged until the next one: {code}");
                }
            });
        }
        Ok(())
    }

    async fn write_accepted(&self) -> Result<(), &'static str> {
        let accepted = self.accepted.clone();
        self.run(move |conn| write_accepted(conn, accepted)).await
    }

    /// Write the collected wakes before the process ends. Blocks for at most
    /// the remaining shutdown budget.
    pub(super) fn stop(&self, budget: Duration) {
        let wakes = {
            let mut accepted = self.accepted.lock();
            accepted.stopped = true;
            accepted.since = None;
            std::mem::take(&mut accepted.wakes)
        };
        if wakes.is_empty() {
            return;
        }
        let written = self
            .app
            .open_db(&self.database)
            .map_err(|error| error.to_string())
            .and_then(|db| display_records::acknowledged_at_stop(&db, &wakes, budget));
        if let Err(error) = written {
            log::warn!(
                "{} accepted display wake(s) not written at stop: {error}",
                wakes.len()
            );
        }
    }

    pub(super) async fn prepare_awaited_notice(
        &self,
        id: String,
        bytes: Vec<u8>,
    ) -> Result<bool, &'static str> {
        self.run(move |conn| {
            display_records::prepare_awaited_notice(conn, &id, &bytes, display_records::now_ms())
        })
        .await
    }

    pub(super) async fn activate_awaited_notice(&self, id: String) -> Result<(), &'static str> {
        let pending = self.pending_notices.clone();
        let started_at_ms = self.started_at_ms;
        self.run(move |conn| {
            let now = display_records::now_ms();
            display_records::activate_awaited_notice(conn, &id, now)?;
            pending.store(
                display_records::count_pending_notices(conn, now, started_at_ms)?,
                Ordering::Release,
            );
            Ok(())
        })
        .await
    }

    pub(super) async fn commit_awaited_notice(&self, id: String) -> Result<bool, &'static str> {
        self.run(move |conn| {
            display_records::commit_awaited_notice(conn, &id, display_records::now_ms())
        })
        .await
    }

    pub(super) async fn discard_unlinked_notice(&self, id: String) -> Result<(), &'static str> {
        self.run(move |conn| display_records::discard_unlinked_notice(conn, &id))
            .await
    }

    pub(super) async fn restore_pending_notice_count(&self) -> Result<usize, &'static str> {
        let pending = self.pending_notices.clone();
        let started_at_ms = self.started_at_ms;
        self.run(move |conn| {
            let count = display_records::count_pending_notices(
                conn,
                display_records::now_ms(),
                started_at_ms,
            )?;
            pending.store(count, Ordering::Release);
            Ok(count)
        })
        .await
    }

    pub(super) async fn pending_notice(&self) -> Result<Option<String>, &'static str> {
        if self.pending_notices.load(Ordering::Acquire) == 0 {
            return Ok(None);
        }
        let now = Instant::now();
        let deferred = self
            .deferred_notices
            .lock()
            .iter()
            .filter_map(|(id, (next, _))| (*next > now).then(|| id.clone()))
            .collect::<Vec<_>>();
        let pending = self.pending_notices.clone();
        let started_at_ms = self.started_at_ms;
        self.run(move |conn| {
            let now = display_records::now_ms();
            let selected = display_records::pending_notice(conn, now, started_at_ms, &deferred)?;
            if selected.is_none() {
                pending.store(
                    display_records::count_pending_notices(conn, now, started_at_ms)?,
                    Ordering::Release,
                );
            }
            Ok(selected)
        })
        .await
    }

    pub(super) async fn acknowledge_pending_notice(&self, id: String) -> Result<(), &'static str> {
        let pending = self.pending_notices.clone();
        let started_at_ms = self.started_at_ms;
        let stored_id = id.clone();
        self.run(move |conn| {
            let now = display_records::now_ms();
            display_records::acknowledged(conn, &stored_id, now)?;
            pending.store(
                display_records::count_pending_notices(conn, now, started_at_ms)?,
                Ordering::Release,
            );
            Ok(())
        })
        .await?;
        self.deferred_notices.lock().remove(&id);
        Ok(())
    }

    pub(super) fn defer_notice(&self, id: String) {
        let now = Instant::now();
        let mut deferred = self.deferred_notices.lock();
        deferred
            .retain(|_, (next, _)| now.saturating_duration_since(*next) < Duration::from_secs(60));
        let entry = deferred
            .entry(id)
            .or_insert((now, Duration::from_millis(100)));
        entry.0 = now + entry.1;
        entry.1 = (entry.1 * 2).min(Duration::from_secs(5));
    }

    pub(super) async fn read(
        &self,
        id: String,
        at_ms: i64,
    ) -> Result<Vec<u8>, subc_protocol::ErrorBody> {
        match self
            .run(move |conn| display_records::read(conn, &id, at_ms))
            .await
        {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(subc_protocol::ErrorBody::new(
                cortexkit_role_tool_display::DISPLAY_RECORD_UNKNOWN,
                "display record is unknown",
            )),
            Err(code) => {
                log::warn!("display pull store unavailable: {code}");
                Err(cortexkit_role_tool_display::not_ready())
            }
        }
    }
}

async fn run<T: Send + 'static>(
    app: Arc<App>,
    database: PathBuf,
    action: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, &'static str> {
    tokio::task::spawn_blocking(move || {
        let db = app.open_db(&database).map_err(|_| "display_store_open")?;
        let conn = db.lock().map_err(|_| "display_store_poisoned")?;
        action(&conn).map_err(|_| "display_store_query")
    })
    .await
    .map_err(|_| "display_store_worker")?
}

/// Take the collected wakes only now, with the connection in hand: a job that
/// never runs loses none, and a failed write puts them back.
fn write_accepted(
    conn: &rusqlite::Connection,
    accepted: Arc<parking_lot::Mutex<Accepted>>,
) -> rusqlite::Result<()> {
    let (wakes, since) = {
        let mut accepted = accepted.lock();
        (std::mem::take(&mut accepted.wakes), accepted.since.take())
    };
    if wakes.is_empty() {
        return Ok(());
    }
    let written = display_records::acknowledged_together(
        conn,
        wakes.iter().map(|(id, at)| (id.as_str(), *at)),
    );
    if written.is_err() {
        let mut accepted = accepted.lock();
        accepted.since = since;
        for (id, at) in wakes {
            accepted.wakes.entry(id).or_insert(at);
        }
    }
    written
}
