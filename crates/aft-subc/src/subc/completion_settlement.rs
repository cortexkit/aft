use super::{completion_dedupe, CompletionSettlements};
use crate::bash_background::{task_identity_scope, BgTaskRegistry, TaskIdentity};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::OnceLock;

pub(super) struct Settlement {
    pub(super) registry: BgTaskRegistry,
    pub(super) task_key: completion_dedupe::TaskKey,
    pub(super) owner: TaskIdentity,
    pub(super) state: std::sync::Arc<std::sync::Mutex<CompletionSettlements>>,
}

impl Settlement {
    fn run(&self) {
        let task = &self.task_key.1;
        let _scope = task_identity_scope(Some(self.owner.clone()));
        if !self
            .registry
            .ack_completions_for_session(Some(&self.owner.session), std::slice::from_ref(task))
            .contains(task)
        {
            log::warn!("runner notice task={task}: could not durably settle completion for {:?}; suppressing near-term replay", self.owner);
        }
    }
}

enum Work {
    Settle(Settlement),
    #[cfg(test)]
    Barrier(std::sync::mpsc::Sender<()>),
}

impl Drop for Settlement {
    fn drop(&mut self) {
        completion_dedupe::finished(&self.state, self.task_key.clone());
    }
}

fn sender() -> Result<&'static SyncSender<Work>, &'static String> {
    static WORKER: OnceLock<Result<SyncSender<Work>, String>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            // A single process-wide writer serializes all roots, including jobs
            // queued by different connections. Admission never waits for disk or
            // queue capacity; a full queue leaves the task pending until restart.
            let (tx, rx) = sync_channel(1024);
            std::thread::Builder::new()
                .name("aft-completion-settlement".into())
                .spawn(move || {
                    while let Ok(work) = rx.recv() {
                        match work {
                            Work::Settle(job) => {
                                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()))
                                    .is_err()
                                {
                                    log::warn!("runner notice task={}: durable settlement worker panicked for {:?}; suppressing near-term replay", job.task_key.1, job.owner);
                                }
                            }
                            #[cfg(test)]
                            Work::Barrier(done) => {
                                let _ = done.send(());
                            }
                        }
                    }
                })
                .map(|_| tx)
                .map_err(|error| error.to_string())
        })
        .as_ref()
}

pub(super) fn enqueue(job: Settlement) -> Result<(), String> {
    sender()
        .map_err(Clone::clone)?
        .try_send(Work::Settle(job))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
pub(super) fn wait_for_settlements() {
    let (done, finished) = std::sync::mpsc::channel();
    assert!(sender().unwrap().send(Work::Barrier(done)).is_ok());
    finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
}
