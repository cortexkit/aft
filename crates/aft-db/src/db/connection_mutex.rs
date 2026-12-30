//! The mutex a shared SQLite connection sits behind, with a record of who
//! holds it.
//!
//! One `aft.db` connection serves every project root, session and background
//! job in the process, so a caller that keeps its guard for seconds stalls all
//! of them. A waiter can only measure its own wait; it cannot say whom it
//! waited for. [`DbMutex`] remembers where each guard was taken (the caller's
//! source location, recorded through `#[track_caller]`, so no call site passes
//! a label and no backtrace is captured). When a guard is released after more
//! than [`LONG_HOLD`], it logs one warning naming that location, how long the
//! guard was held, and how much of that time SQLite spent running statements
//! on the holding thread. The warning comes from the guard's release, so a
//! long hold logs once however many callers queued behind it.

use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError, TryLockError, TryLockResult};
use std::time::{Duration, Instant};

use super::TrackedConnection;

/// Holds longer than this are logged when the guard is released.
pub const LONG_HOLD: Duration = Duration::from_secs(1);

/// Characters of the slowest statement's SQL kept for the warning.
const SQL_EXCERPT_CHARS: usize = 160;

/// A [`TrackedConnection`] behind a mutex whose guards report long holds.
///
/// It mirrors the `std::sync::Mutex` API its callers use (`lock`, `try_lock`
/// with the standard poison and would-block results, `into_inner`,
/// `get_mut`), so swapping it in changes no locking behaviour.
pub struct DbMutex {
    inner: Mutex<TrackedConnection>,
    storage_dir: Option<PathBuf>,
    /// See [`DbMutex::identity`].
    identity: u64,
    /// Uses of saved policies that storage maintenance still has to write.
    /// They sit beside the connection so that noting one never waits for it.
    policy_uses: super::remote_exec::PendingPolicyUses,
    /// How far this process has swept the database's call ledger.
    ledger_swept: super::call_ledger::SweptThrough,
    damaged: AtomicBool,
}

impl DbMutex {
    pub fn new(connection: TrackedConnection) -> Self {
        static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let storage_dir = connection
            .path()
            .filter(|path| !path.is_empty())
            .and_then(|path| Path::new(path).parent())
            .map(|path| {
                if path.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    path
                }
                .to_owned()
            });
        Self {
            inner: Mutex::new(connection),
            storage_dir,
            identity: OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            policy_uses: Default::default(),
            ledger_swept: Default::default(),
            damaged: AtomicBool::new(false),
        }
    }

    /// Whether SQLite met a damaged part of the file on this connection. It
    /// takes no more writes from then on; see [`super::damage`].
    pub fn is_damaged(&self) -> bool {
        self.damaged.load(Ordering::Acquire)
    }

    fn close_damaged(&self, connection: &TrackedConnection, error: &str) {
        if self.is_damaged() {
            return;
        }
        connection.stop_writes();
        if let Some(path) = connection.path().filter(|path| !path.is_empty()) {
            super::damage::record(Path::new(path), error);
        }
        self.damaged.store(true, Ordering::Release);
    }

    /// The folder holding the primary database, without waiting for SQLite.
    pub fn storage_dir(&self) -> Option<&Path> {
        self.storage_dir.as_deref()
    }

    /// A number no other connection of this process has or gets. An address
    /// can't tell two connections apart once the first one is closed.
    pub fn identity(&self) -> u64 {
        self.identity
    }

    pub(super) fn ledger_swept(&self) -> &super::call_ledger::SweptThrough {
        &self.ledger_swept
    }

    pub fn policy_uses(&self) -> &super::remote_exec::PendingPolicyUses {
        &self.policy_uses
    }

    /// Blocks until the connection is free. The caller's source location is
    /// recorded as the holder.
    #[track_caller]
    pub fn lock(&self) -> LockResult<DbGuard<'_>> {
        let site = Location::caller();
        match self.inner.lock() {
            Ok(guard) => Ok(DbGuard::new(guard, site, self)),
            Err(poisoned) => Err(PoisonError::new(DbGuard::new(
                poisoned.into_inner(),
                site,
                self,
            ))),
        }
    }

    /// Takes the connection only if it is free right now. The caller's source
    /// location is recorded as the holder.
    #[track_caller]
    pub fn try_lock(&self) -> TryLockResult<DbGuard<'_>> {
        let site = Location::caller();
        match self.inner.try_lock() {
            Ok(guard) => Ok(DbGuard::new(guard, site, self)),
            Err(TryLockError::Poisoned(poisoned)) => Err(TryLockError::Poisoned(PoisonError::new(
                DbGuard::new(poisoned.into_inner(), site, self),
            ))),
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
        }
    }

    /// Whether some thread holds the connection right now. Unlike `try_lock`
    /// it records no hold.
    pub(crate) fn is_held(&self) -> bool {
        matches!(self.inner.try_lock(), Err(TryLockError::WouldBlock))
    }

    pub fn into_inner(self) -> LockResult<TrackedConnection> {
        self.inner.into_inner()
    }

    pub fn get_mut(&mut self) -> LockResult<&mut TrackedConnection> {
        self.inner.get_mut()
    }

    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    pub fn clear_poison(&self) {
        self.inner.clear_poison();
    }
}

impl From<TrackedConnection> for DbMutex {
    fn from(connection: TrackedConnection) -> Self {
        Self::new(connection)
    }
}

impl std::fmt::Debug for DbMutex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

/// Exclusive access to the connection, released on drop. Dereferences to
/// [`TrackedConnection`] exactly like the standard guard did.
pub struct DbGuard<'a> {
    /// Released by hand in `drop`, before the warning is written, so logging
    /// never extends the hold it reports.
    guard: ManuallyDrop<MutexGuard<'a, TrackedConnection>>,
    owner: &'a DbMutex,
    site: &'static Location<'static>,
    acquired: Instant,
    /// Identifies this guard's own record among the thread's active ones, so
    /// guards released in any order each take back only their own record.
    hold_id: u64,
}

impl<'a> DbGuard<'a> {
    fn new(
        guard: MutexGuard<'a, TrackedConnection>,
        site: &'static Location<'static>,
        owner: &'a DbMutex,
    ) -> Self {
        let hold_id = NEXT_HOLD_ID
            .try_with(|next| {
                let id = next.get();
                next.set(id.wrapping_add(1));
                id
            })
            .unwrap_or(u64::MAX);
        let _ = ACTIVE_HOLDS.try_with(|holds| {
            if let Ok(mut holds) = holds.try_borrow_mut() {
                holds.push((hold_id, SqlDuringHold::default()));
            }
        });
        Self {
            guard: ManuallyDrop::new(guard),
            owner,
            site,
            acquired: Instant::now(),
            hold_id,
        }
    }
}

impl std::ops::Deref for DbGuard<'_> {
    type Target = TrackedConnection;

    fn deref(&self) -> &TrackedConnection {
        &self.guard
    }
}

impl std::ops::DerefMut for DbGuard<'_> {
    fn deref_mut(&mut self) -> &mut TrackedConnection {
        &mut self.guard
    }
}

impl std::fmt::Debug for DbGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.guard.fmt(f)
    }
}

impl Drop for DbGuard<'_> {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        let hold_id = self.hold_id;
        let sql = ACTIVE_HOLDS
            .try_with(|holds| {
                let mut holds = holds.try_borrow_mut().ok()?;
                let index = holds.iter().position(|(id, _)| *id == hold_id)?;
                Some(holds.remove(index).1)
            })
            .ok()
            .flatten()
            .unwrap_or_default();
        let store = self.guard.store().label();
        if let Some(error) = sql
            .damage
            .filter(|_| self.guard.store() == super::SqliteStore::AftDb)
        {
            // Before the release, so that no other thread writes in between.
            self.owner.close_damaged(&self.guard, error);
        }
        // SAFETY: `guard` is dropped exactly once, here, and never used again.
        unsafe { ManuallyDrop::drop(&mut self.guard) };
        let hold = Hold {
            site: self.site,
            held,
            store,
            sql,
        };
        #[cfg(any(test, feature = "test-support"))]
        test_support::observe(&hold);
        if held > LONG_HOLD {
            hold.log_warning();
        }
    }
}

/// SQL that finished on one thread while it held a guard.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SqlDuringHold {
    pub statements: u64,
    pub total: Duration,
    pub slowest: Duration,
    /// The start of the slowest statement's SQL text, whitespace collapsed.
    pub slowest_sql: String,
    /// SQLite's words for a damaged part of the file that a statement met.
    pub damage: Option<&'static str>,
}

impl SqlDuringHold {
    fn note(&mut self, elapsed: Duration, sql: impl FnOnce() -> String) {
        self.statements += 1;
        self.total += elapsed;
        if self.statements == 1 || elapsed > self.slowest {
            self.slowest = elapsed;
            self.slowest_sql = sql();
        }
    }
}

thread_local! {
    /// One record per guard this thread holds, in acquisition order, keyed by
    /// the guard's id. A statement counts toward every guard held when it
    /// finished; a released guard removes only its own entry.
    static ACTIVE_HOLDS: RefCell<Vec<(u64, SqlDuringHold)>> = const { RefCell::new(Vec::new()) };
    static NEXT_HOLD_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Called from SQLite's error log, on the thread whose statement met a damaged
/// part of a file. It runs inside SQLite, so it only leaves a note for the
/// release of the guard taken last. A database that this thread uses without a
/// guard has its own error handling.
pub(super) fn note_damage(error: &'static str) {
    let _ = ACTIVE_HOLDS.try_with(|holds| {
        if let Ok(mut holds) = holds.try_borrow_mut() {
            if let Some((_, hold)) = holds.last_mut() {
                hold.damage.get_or_insert(error);
            }
        }
    });
}

/// Called by the SQLite profile hook of a tracked `aft.db` connection when a
/// statement finishes. Statements run while the thread holds no guard are
/// ignored. `sql` is read at most once, and only for a statement that becomes
/// the slowest of some guard's hold.
pub(crate) fn note_statement(elapsed: Duration, sql: impl FnOnce() -> String) {
    let _ = ACTIVE_HOLDS.try_with(|holds| {
        let Ok(mut holds) = holds.try_borrow_mut() else {
            return;
        };
        let mut sql = Some(sql);
        let mut text: Option<String> = None;
        for (_, record) in holds.iter_mut() {
            record.note(elapsed, || {
                text.get_or_insert_with(|| sql.take().map(|read| read()).unwrap_or_default())
                    .clone()
            });
        }
    });
}

/// Collapses whitespace and keeps the first [`SQL_EXCERPT_CHARS`] characters,
/// so one statement fits on one log line.
pub(crate) fn sql_excerpt(sql: &str) -> String {
    let mut excerpt = String::new();
    for (index, word) in sql.split_whitespace().enumerate() {
        if index > 0 {
            excerpt.push(' ');
        }
        excerpt.push_str(word);
        if excerpt.chars().count() >= SQL_EXCERPT_CHARS {
            break;
        }
    }
    if excerpt.chars().count() > SQL_EXCERPT_CHARS {
        excerpt = excerpt.chars().take(SQL_EXCERPT_CHARS).collect();
    }
    excerpt
}

/// One released guard.
#[derive(Clone, Debug)]
pub struct Hold {
    pub site: &'static Location<'static>,
    pub held: Duration,
    pub store: &'static str,
    pub sql: SqlDuringHold,
}

impl Hold {
    fn log_warning(&self) {
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        tracing::warn!(
            site = %format_args!("{}:{}", self.site.file(), self.site.line()),
            held_ms = %format_args!("{:.1}", ms(self.held)),
            store = self.store,
            sql_statement_count = self.sql.statements,
            sql_ms = %format_args!("{:.1}", ms(self.sql.total)),
            slowest_sql_ms = %format_args!("{:.1}", ms(self.sql.slowest)),
            slowest_sql = ?self.sql.slowest_sql,
            "long database connection hold"
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::Hold;
    use std::cell::RefCell;

    thread_local! {
        static RECORDED: RefCell<Option<Vec<Hold>>> = const { RefCell::new(None) };
    }

    pub(super) fn observe(hold: &Hold) {
        let _ = RECORDED.try_with(|recorded| {
            if let Ok(mut recorded) = recorded.try_borrow_mut() {
                if let Some(recorded) = recorded.as_mut() {
                    recorded.push(hold.clone());
                }
            }
        });
    }

    /// Runs `work` and returns every guard it released on this thread, in
    /// release order, whatever the hold time.
    pub fn record_holds<T>(work: impl FnOnce() -> T) -> (T, Vec<Hold>) {
        let previous = RECORDED.with(|recorded| recorded.replace(Some(Vec::new())));
        let value = work();
        let holds = RECORDED
            .with(|recorded| recorded.replace(previous))
            .unwrap_or_default();
        (value, holds)
    }

    /// The warning text a released guard logs when held past the threshold.
    pub fn warning(hold: &Hold) -> String {
        let (_, lines) = crate::logging::capture_log_lines(|| hold.log_warning());
        lines.into_iter().next().expect("database hold warning")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{record_holds, warning};
    use super::*;
    use std::sync::Arc;

    fn shared(dir: &std::path::Path, name: &str) -> Arc<DbMutex> {
        Arc::new(DbMutex::new(crate::db::open(&dir.join(name)).unwrap()))
    }

    /// A hold past the threshold is reported once, by the holder, naming the
    /// line that took the guard and the SQL it ran; a caller that queued
    /// behind it reports only its own short hold.
    #[test]
    fn a_long_hold_is_reported_once_by_its_holder_with_site_and_sql() {
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path(), "aft.db");
        let (waiter_started, waiter_started_rx) = std::sync::mpsc::channel();
        let (((site_line, waiter), holds), lines) = crate::logging::capture_log_lines(|| {
            record_holds(|| {
                let site_line = line!() + 1;
                let conn = db.lock().unwrap();
                conn.query_row("SELECT count(*) FROM bash_tasks", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
                let waiter = {
                    let db = Arc::clone(&db);
                    std::thread::spawn(move || {
                        let started = Instant::now();
                        waiter_started.send(()).unwrap();
                        let (waited, holds) = record_holds(|| {
                            let _conn = db.lock().unwrap();
                            started.elapsed()
                        });
                        (waited, holds)
                    })
                };
                waiter_started_rx.recv().unwrap();
                std::thread::sleep(LONG_HOLD + Duration::from_millis(200));
                drop(conn);
                (site_line, waiter.join().unwrap())
            })
        });
        let warnings: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("long database connection hold"))
            .collect();
        assert_eq!(warnings.len(), 1, "{lines:?}");
        assert!(warnings[0].starts_with("WARN "), "{lines:?}");
        assert!(
            warnings[0].contains(&format!("site={}:{site_line} ", file!())),
            "{lines:?}"
        );
        assert_warning_fields(warnings[0]);
        assert_eq!(holds.len(), 1, "{holds:?}");
        let hold = &holds[0];
        assert_eq!(hold.site.file(), file!());
        assert_eq!(hold.site.line(), site_line);
        assert!(hold.held > LONG_HOLD, "{hold:?}");
        assert_eq!(hold.store, "aft.db");
        assert_eq!(hold.sql.statements, 1, "{hold:?}");
        assert!(hold
            .sql
            .slowest_sql
            .starts_with("SELECT count(*) FROM bash_tasks"));
        assert!(hold.sql.total < hold.held);
        let text = warning(hold);
        assert!(
            text.contains(&format!("site={}:{site_line} ", file!())),
            "{text}"
        );
        assert!(text.contains("sql_statement_count=1 "), "{text}");

        let (waited, waiter_holds) = waiter;
        assert!(waited > LONG_HOLD, "the waiter never queued: {waited:?}");
        assert_eq!(waiter_holds.len(), 1);
        assert!(waiter_holds[0].held < LONG_HOLD, "{waiter_holds:?}");
        assert_eq!(waiter_holds[0].sql.statements, 0);
        assert!(warning(&waiter_holds[0]).contains("sql_statement_count=0 "));
    }

    /// The store, the hold time and the SQL fields of a logged warning for a
    /// hold that ran one `SELECT count(*) FROM bash_tasks`.
    fn assert_warning_fields(line: &str) {
        assert!(line.contains(" store=aft.db "), "{line}");
        assert!(line.contains(" sql_statement_count=1 "), "{line}");
        assert!(line.contains(" sql_ms="), "{line}");
        assert!(line.contains(" slowest_sql_ms="), "{line}");
        assert!(
            line.ends_with(" slowest_sql=\"SELECT count(*) FROM bash_tasks\""),
            "{line}"
        );
        let held_ms: f64 = line
            .split(" held_ms=")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no held_ms in {line}"));
        assert!(held_ms > LONG_HOLD.as_secs_f64() * 1000.0, "{line}");
    }

    /// A guard taken with `try_lock` is named by its own call site too, and
    /// a hold under the threshold logs nothing.
    #[test]
    fn try_lock_holds_warn_with_their_site_and_short_holds_log_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path(), "aft.db");
        let ((), short) = crate::logging::capture_log_lines(|| {
            let conn = db.try_lock().unwrap();
            conn.query_row("SELECT count(*) FROM bash_tasks", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        });
        assert!(
            !short
                .iter()
                .any(|line| line.contains("long database connection hold")),
            "{short:?}"
        );
        let (site_line, lines) = crate::logging::capture_log_lines(|| {
            let site_line = line!() + 1;
            let conn = db.try_lock().unwrap();
            conn.query_row("SELECT count(*) FROM bash_tasks", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
            std::thread::sleep(LONG_HOLD + Duration::from_millis(100));
            drop(conn);
            site_line
        });
        let warnings: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("long database connection hold"))
            .collect();
        assert_eq!(warnings.len(), 1, "{lines:?}");
        assert!(warnings[0].starts_with("WARN "), "{lines:?}");
        assert!(
            warnings[0].contains(&format!("site={}:{site_line} ", file!())),
            "{lines:?}"
        );
        assert_warning_fields(warnings[0]);
    }

    /// Statements run under a second guard count toward the first one too,
    /// since they ran while the first was held; statements run with no guard
    /// held are not counted at all.
    #[test]
    fn nested_holds_attribute_sql_to_every_guard_held_at_the_time() {
        let dir = tempfile::tempdir().unwrap();
        let outer_db = shared(dir.path(), "outer.db");
        let inner_db = shared(dir.path(), "inner.db");
        let ((), holds) = record_holds(|| {
            outer_db
                .lock()
                .unwrap()
                .execute_batch("CREATE TABLE unguarded(x)")
                .unwrap();
            let unguarded = crate::db::open(&dir.path().join("loose.db")).unwrap();
            unguarded.execute("CREATE TABLE loose(x)", []).unwrap();
            let outer = outer_db.lock().unwrap();
            outer
                .execute("INSERT INTO unguarded VALUES (1)", [])
                .unwrap();
            {
                let inner = inner_db.try_lock().unwrap();
                inner.query_row("SELECT 1", [], |_| Ok(())).unwrap();
                inner.query_row("SELECT 2", [], |_| Ok(())).unwrap();
            }
            drop(outer);
            unguarded
                .execute("INSERT INTO loose VALUES (1)", [])
                .unwrap();
        });
        let counts: Vec<_> = holds.iter().map(|hold| hold.sql.statements).collect();
        // The CREATE hold, the inner hold, then the outer hold.
        assert_eq!(counts, [1, 2, 3], "{holds:?}");
    }

    /// Guards on two connections released in the order they were taken, not
    /// the reverse: each long-hold warning names only SQL that ran while its
    /// own guard was held, and SQL run once both are released counts toward
    /// no guard.
    #[test]
    fn guards_released_out_of_order_keep_their_own_sql() {
        let dir = tempfile::tempdir().unwrap();
        let a_db = shared(dir.path(), "a.db");
        let b_db = shared(dir.path(), "b.db");
        let loose = crate::db::open(&dir.path().join("loose.db")).unwrap();
        fn select(conn: &rusqlite::Connection, sql: &str) {
            conn.query_row(sql, [], |_| Ok(())).unwrap();
        }
        let (((a_line, b_line, c_line), holds), lines) = crate::logging::capture_log_lines(|| {
            record_holds(|| {
                let a_line = line!() + 1;
                let a = a_db.lock().unwrap();
                select(&a, "SELECT 'only a'");
                let b_line = line!() + 1;
                let b = b_db.lock().unwrap();
                select(&b, "SELECT 'a and b'");
                std::thread::sleep(LONG_HOLD + Duration::from_millis(100));
                drop(a);
                select(&b, "SELECT 'only b'");
                drop(b);
                select(&loose, "SELECT 'after both'");
                let c_line = line!() + 1;
                let c = a_db.lock().unwrap();
                drop(c);
                select(&loose, "SELECT 'after all'");
                (a_line, b_line, c_line)
            })
        });
        let sites: Vec<_> = holds.iter().map(|hold| hold.site.line()).collect();
        assert_eq!(sites, [a_line, b_line, c_line], "{holds:?}");
        let (a, b, c) = (&holds[0].sql, &holds[1].sql, &holds[2].sql);
        assert_eq!(a.statements, 2, "{a:?}");
        assert!(
            ["SELECT 'only a'", "SELECT 'a and b'"].contains(&a.slowest_sql.as_str()),
            "{a:?}"
        );
        assert_eq!(b.statements, 2, "{b:?}");
        assert!(
            ["SELECT 'a and b'", "SELECT 'only b'"].contains(&b.slowest_sql.as_str()),
            "{b:?}"
        );
        assert_eq!(c.statements, 0, "{c:?}");

        let warnings: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("long database connection hold"))
            .collect();
        assert_eq!(warnings.len(), 2, "{lines:?}");
        for (line, own) in [
            (a_line, ["'only a'", "'a and b'"]),
            (b_line, ["'a and b'", "'only b'"]),
        ] {
            let warning = warnings
                .iter()
                .find(|warning| warning.contains(&format!("site={}:{line} ", file!())))
                .unwrap_or_else(|| panic!("no warning for line {line}: {lines:?}"));
            assert!(warning.contains(" sql_statement_count=2 "), "{warning}");
            assert!(own.iter().any(|sql| warning.contains(sql)), "{warning}");
            assert!(!warning.contains("after"), "{warning}");
        }
    }

    #[test]
    fn poisoned_and_busy_results_match_the_standard_mutex() {
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path(), "aft.db");
        let held = db.lock().unwrap();
        assert!(matches!(db.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        let poisoner = Arc::clone(&db);
        let _ = std::thread::spawn(move || {
            let _conn = poisoner.lock().unwrap();
            panic!("poison the connection mutex");
        })
        .join();
        assert!(db.is_poisoned());
        let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
        conn.query_row("SELECT 1", [], |_| Ok(())).unwrap();
        drop(conn);
        assert!(matches!(db.try_lock(), Err(TryLockError::Poisoned(_))));
        db.clear_poison();
        assert!(db.try_lock().is_ok());
    }

    #[test]
    fn sql_excerpt_collapses_whitespace_and_bounds_length() {
        assert_eq!(
            sql_excerpt("SELECT a,\n   b FROM t\tWHERE x"),
            "SELECT a, b FROM t WHERE x"
        );
        let long = format!("SELECT {}", "column_name, ".repeat(40));
        assert_eq!(sql_excerpt(&long).chars().count(), SQL_EXCERPT_CHARS);
    }
}
