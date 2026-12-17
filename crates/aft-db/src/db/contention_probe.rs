//! Opt-in contention diagnostics for child-process tests. Pointer identities
//! refer to objects in the child, not to addresses in the test process.

use std::path::{Path, PathBuf};
use std::sync::{LockResult, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::TrackedConnection;

fn directory() -> Option<PathBuf> {
    std::env::var_os("AFT_TEST_MAINTENANCE_RETRY_GATE").map(PathBuf::from)
}

fn publish(directory: &Path, name: &str, evidence: &Value) {
    // Readers must never observe a partially written event, including on Windows.
    let temporary = directory.join(format!("{name}.tmp"));
    std::fs::write(&temporary, evidence.to_string()).expect("write contention evidence");
    std::fs::rename(temporary, directory.join(name)).expect("publish contention evidence");
}

/// Signal the fixture once a reopen has taken the App slot and wait for its
/// release before opening SQLite. The fixture keeps its real SQLite lock held.
#[cfg(feature = "test-hooks")]
pub(super) fn wait_for_single_attempt_release() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static USED: AtomicBool = AtomicBool::new(false);
    let Ok(address) = std::env::var("AFT_TEST_SINGLE_ATTEMPT_GATE") else {
        return;
    };
    if USED.swap(true, Ordering::Relaxed) {
        return;
    }
    drop(wait_for_retry_gate(&address));
}

/// Park a retry before it takes the App slot so a new configure can open
/// another database. The caller retains the socket until publication finishes.
#[cfg(feature = "test-hooks")]
pub fn wait_for_retry_before_app_open(mode: super::OpenMode) -> Option<std::net::TcpStream> {
    if mode != super::OpenMode::SingleAttempt {
        return None;
    }
    let address = std::env::var("AFT_TEST_BEFORE_RETRY_APP_OPEN_GATE").ok()?;
    Some(wait_for_retry_gate(&address))
}

#[cfg(feature = "test-hooks")]
fn wait_for_retry_gate(address: &str) -> std::net::TcpStream {
    use std::io::Read;
    use std::net::{SocketAddr, TcpStream};

    let address: SocketAddr = address.parse().expect("database retry test gate address");
    assert!(address.ip().is_loopback());
    let ceiling = Duration::from_secs(60);
    let mut stream =
        TcpStream::connect_timeout(&address, ceiling).expect("connect retry test gate");
    stream.set_read_timeout(Some(ceiling)).unwrap();
    stream
        .read_exact(&mut [0])
        .expect("release retry test gate");
    stream
}

/// Pause after a real SQLite BUSY result. Observe the actual mutex rather than
/// assuming the caller dropped its guard. The ceiling only bounds abandoned
/// fixtures; a test must finish its reads before releasing the retry.
pub(super) fn maintenance_retry_checkpoint(
    db: &Mutex<TrackedConnection>,
    connection_id: usize,
    attempt_elapsed: Duration,
) {
    let Some(directory) = directory() else {
        return;
    };
    // Multiple maintenance tasks share this gate. Only the first publishes its
    // observation; all of them stay paused until the test releases them.
    let first = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("owner"))
        .is_ok();
    let mut evidence = json!({
        "mutex_id": format!("{db:p}"),
        "connection_id": connection_id,
        "sqlite_busy": true,
        "attempt_elapsed_us": attempt_elapsed.as_micros(),
    });
    if first {
        publish(&directory, "busy", &evidence);
    }
    let mut observed_release = false;
    let ceiling = Instant::now() + Duration::from_secs(120);
    while !directory.join("release").exists() && Instant::now() < ceiling {
        if first && !observed_release {
            // A retention candidate read or another request may briefly own the
            // mutex after maintenance drops it. Observe a successful acquisition
            // during the pause, not a single scheduling-dependent sample.
            let observed_connection = db
                .try_lock()
                .ok()
                .map(|conn| &*conn as *const TrackedConnection as usize);
            if let Some(observed_connection) = observed_connection {
                evidence["observed_connection_id"] = json!(observed_connection);
                evidence["mutex_available"] = json!(true);
                crate::slog_debug!("maintenance write busy retry paused: {evidence}");
                publish(&directory, "paused", &evidence);
                observed_release = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if first {
        std::fs::remove_file(directory.join("paused")).ok();
        crate::slog_debug!("maintenance write busy retry resumed");
    }
}

/// Record the connection actually acquired by db_get_state and whether its
/// acquisition queued on the shared mutex. No gate means the normal lock path.
pub fn lock_state_read(
    db: &Mutex<TrackedConnection>,
) -> LockResult<MutexGuard<'_, TrackedConnection>> {
    let Some(directory) = directory() else {
        return db.lock();
    };
    let started = Instant::now();
    let requested = json!({
        "mutex_id": format!("{db:p}"),
        "maintenance_paused": directory.join("paused").exists(),
    });
    publish(&directory, "read-requested", &requested);
    let lock_started = Instant::now();
    let (result, waited) = match db.try_lock() {
        Err(TryLockError::WouldBlock) => {
            publish(&directory, "read-waiting", &requested);
            (db.lock(), true)
        }
        result => (
            result.map_err(|error| match error {
                TryLockError::Poisoned(error) => error,
                TryLockError::WouldBlock => unreachable!(),
            }),
            false,
        ),
    };
    let lock_elapsed = lock_started.elapsed();
    if let Ok(conn) = &result {
        let evidence = json!({
            "mutex_id": format!("{db:p}"),
            "connection_id": &**conn as *const TrackedConnection as usize,
            "waited_for_mutex": waited,
            "lock_elapsed_us": lock_elapsed.as_micros(),
            "probe_elapsed_us": started.elapsed().as_micros(),
            "maintenance_paused": directory.join("paused").exists(),
        });
        crate::slog_debug!("state database read acquired: {evidence}");
        publish(&directory, "read-acquired", &evidence);
    }
    result
}
