use crate::bash_background::registry::BgTaskSnapshot;
use crate::capture::{self, Facts};
use crate::protocol::BgTaskStatus;

pub struct BashKillFacts {
    pub task_id: String,
    pub state: BgTaskStatus,
    pub exit_code: Option<i64>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub description: Option<String>,
    pub command: Option<String>,
}

pub(super) fn store(snapshot: BgTaskSnapshot, same_session: bool) {
    let Some(slot) = capture::current() else {
        return;
    };
    // The project fallback can stop a task from another session. Its summary
    // can report the outcome without copying that session's command or label.
    slot.store(Facts::BashKill(BashKillFacts {
        task_id: snapshot.info.task_id,
        state: snapshot.info.status,
        exit_code: snapshot.exit_code,
        started_at: snapshot.info.started_at,
        finished_at: snapshot.finished_at,
        description: snapshot.description.filter(|_| same_session),
        command: snapshot.display_command.filter(|_| same_session),
    }));
}
