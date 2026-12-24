//! Daemon connections for remote jobs, several jobs on each.
//!
//! The daemon allows a module 256 connections in all. With one connection for
//! each job, a long queue of builds used them up, and then nothing else of AFT
//! could connect either: new jobs were refused and completion notices waited.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};

use subc_client_rs::{ConsumerError, ConsumerOptions, SubcConsumer};
use tokio::runtime::Handle;
use tokio::sync::OnceCell;

/// Jobs of one session share a route, and the daemon carries 24 open requests
/// on one route, so this stays well below that.
const JOBS_AT_ONCE: usize = 8;
/// Routes stay open until their connection closes. A connection that has served
/// this many jobs takes no more, so its routes go once those jobs have ended.
const JOBS_IN_ALL: usize = 64;

/// The runtime of all remote job workers. The client library starts a
/// connection's reader and writer on the runtime of whoever opens it, or opens
/// it again after a loss, so a shared connection needs one that outlives every
/// single job.
pub(crate) fn runtime() -> std::io::Result<&'static Handle> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    static STARTING: Mutex<()> = Mutex::new(());
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime.handle());
    }
    let _starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
    if RUNTIME.get().is_none() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("aft-remote-io")
            .enable_all()
            .build()?;
        let _ = RUNTIME.set(runtime);
    }
    Ok(RUNTIME.get().expect("set above").handle())
}

#[derive(Default)]
struct Connection {
    consumer: OnceCell<Arc<SubcConsumer>>,
}

struct Slot {
    connection: Weak<Connection>,
    served: usize,
}

/// One job's place on a connection. The connection closes with its last place.
pub(super) struct Place {
    connection: Arc<Connection>,
}

type Slots = HashMap<PathBuf, Vec<Slot>>;
static SLOTS: LazyLock<Mutex<Slots>> = LazyLock::new(Default::default);

fn take(slots: &mut Slots, path: &Path) -> Place {
    slots.retain(|_, slots| {
        slots.retain(|slot| slot.connection.strong_count() > 0);
        !slots.is_empty()
    });
    let slots = slots.entry(path.to_path_buf()).or_default();
    for slot in slots.iter_mut() {
        // Each place holds the connection once, so the count is that of its jobs.
        if slot.served < JOBS_IN_ALL && slot.connection.strong_count() < JOBS_AT_ONCE {
            if let Some(connection) = slot.connection.upgrade() {
                slot.served += 1;
                return Place { connection };
            }
        }
    }
    let connection = Arc::new(Connection::default());
    slots.push(Slot {
        connection: Arc::downgrade(&connection),
        served: 1,
    });
    Place { connection }
}

/// A place on an open connection. Only a caller on [`runtime`] may ask for one.
pub(super) async fn place(path: &Path) -> Result<(Place, Arc<SubcConsumer>), ConsumerError> {
    let place = take(
        &mut SLOTS.lock().unwrap_or_else(PoisonError::into_inner),
        path,
    );
    let consumer = place
        .connection
        .consumer
        .get_or_try_init(|| async {
            aft_base::registration::connect_consumer(
                "exec_remote",
                path,
                ConsumerOptions::default(),
            )
            .await
            .map(Arc::new)
        })
        .await?
        .clone();
    Ok((place, consumer))
}

impl Place {
    /// Keeps further jobs off this connection. Those on it stay.
    pub(super) fn retire(&self) {
        let mut slots = SLOTS.lock().unwrap_or_else(PoisonError::into_inner);
        for slot in slots.values_mut().flatten() {
            if std::ptr::eq(slot.connection.as_ptr(), Arc::as_ptr(&self.connection)) {
                slot.served = JOBS_IN_ALL;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_jobs_share_a_connection_and_a_used_one_takes_no_more() {
        let mut slots = Slots::default();
        let path = Path::new("connection.json");
        let same = |a: &Place, b: &Place| Arc::ptr_eq(&a.connection, &b.connection);

        let mut first: Vec<_> = (0..JOBS_AT_ONCE).map(|_| take(&mut slots, path)).collect();
        assert!(first.iter().all(|place| same(place, &first[0])));
        let ninth = take(&mut slots, path);
        assert!(!same(&ninth, &first[0]));
        assert!(!same(&take(&mut slots, Path::new("other.json")), &ninth));

        // A job that ends makes room on the older connection.
        first.pop();
        let next = take(&mut slots, path);
        assert!(same(&next, &first[0]));
        drop(next);

        let mut served = JOBS_AT_ONCE + 1;
        loop {
            let place = take(&mut slots, path);
            if !same(&place, &first[0]) {
                break;
            }
            served += 1;
        }
        assert_eq!(served, JOBS_IN_ALL);

        drop((first, ninth));
        assert_eq!(slots[path].len(), 2);
        take(&mut slots, path);
        assert_eq!(slots[path].len(), 1);
    }
}
