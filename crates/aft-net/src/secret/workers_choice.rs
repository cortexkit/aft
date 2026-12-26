//! The vault's advertised worker-approval support, shared across commands.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use subc_client_rs::ConsumerOptions;

pub(super) const VAULT: &str = "claustrum";
pub(super) const CAPABILITY: &str = "secret-workers-choice/v1";
const KEEP: Duration = Duration::from_secs(30);
const KEEP_FAILED: Duration = Duration::from_secs(2);
const MAX_DAEMONS: usize = 8;

// An empty slot is a lookup in progress. Forgetting a slot detaches any
// ongoing lookup, so an old answer cannot restore support after a refusal.
type Slot = Arc<OnceLock<(bool, Instant)>>;
static ANSWERS: LazyLock<Mutex<HashMap<PathBuf, Slot>>> = LazyLock::new(Mutex::default);

pub(super) fn prepare(path: &Path) {
    let slot = {
        let mut answers = ANSWERS.lock();
        let now = Instant::now();
        answers.retain(|_, slot| slot.get().is_none_or(|&(_, until)| now < until));
        if answers.contains_key(path) || answers.len() >= MAX_DAEMONS {
            return;
        }
        let slot = Arc::new(OnceLock::new());
        answers.insert(path.to_owned(), Arc::clone(&slot));
        slot
    };
    let path = path.to_owned();
    let background_slot = Arc::clone(&slot);
    if std::thread::Builder::new()
        .name("aft-vault-catalog".into())
        .spawn(move || {
            let answer = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .and_then(|runtime| runtime.block_on(lookup(&path)));
            let keep = if answer.is_some() { KEEP } else { KEEP_FAILED };
            let _ = background_slot.set((answer.unwrap_or(false), Instant::now() + keep));
        })
        .is_err()
    {
        let _ = slot.set((false, Instant::now() + KEEP_FAILED));
    }
}

async fn lookup(path: &Path) -> Option<bool> {
    tokio::time::timeout(crate::secret::port_targets::TIMEOUT, async {
        let consumer = aft_base::registration::connect_consumer(
            "secret_workers_choice",
            path,
            ConsumerOptions::default(),
        )
        .await
        .ok()?;
        let listed = aft_base::protocol::module_list::listed_module(&consumer, VAULT)
            .await
            .ok();
        let _ = consumer.close().await;
        let module = listed??;
        Some(
            module
                .capabilities
                .is_some_and(|caps| caps.provides.iter().any(|name| name == CAPABILITY)),
        )
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn supported(path: &Path) -> bool {
    ANSWERS
        .lock()
        .get(path)
        .and_then(|slot| slot.get())
        .is_some_and(|&(supports, until)| supports && Instant::now() < until)
}

pub(super) fn forget(path: &Path) {
    ANSWERS.lock().remove(path);
}
