//! The start of a command while nobody set `github.shim`.
//!
//! Most of these commands never touch a repository with a bot, so they must
//! not wait for Service Connections. They still have to ask: only a command's
//! start finds out that a bot was connected since the last one.

use super::*;
use crate::gh_shim::{former_names, live_owners};
use std::sync::atomic::{AtomicUsize, Ordering};

/// How long a command waits that starts outside a repository with a bot. The
/// answer usually takes a few milliseconds. A late one counts for the next.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
/// Questions that may be open at once. While Service Connections doesn't
/// answer, further commands start without a wait.
const OPEN_QUESTIONS: usize = 8;

static OPEN: AtomicUsize = AtomicUsize::new(0);

struct Question;

impl Question {
    fn new() -> Option<Self> {
        let open = OPEN.fetch_add(1, Ordering::SeqCst);
        // Dropping the question takes it out of the count again.
        let question = Self;
        (open < OPEN_QUESTIONS).then_some(question)
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn prepare(context: &LaunchContext) -> PreparedLaunch {
    let owners = live_owners::for_daemon();
    let starts_at_a_bot =
        crate::gh_shim::ticket_repository_snapshot(Path::new(&context.seed.project_root))
            .is_some_and(|repository| {
                owners.names_bot_of(&repository) || former_names::leads_to_a_bot(&repository)
            });
    let prepared = if starts_at_a_bot {
        context.prepare_now(true)
    } else {
        prepare_briefly(context)
    };
    if owners.knows_a_bot() {
        prepared
    } else {
        // The command gets no shim, so there is nothing to keep for it.
        context.unprepared()
    }
}

fn prepare_briefly(context: &LaunchContext) -> PreparedLaunch {
    let late = || {
        let mut prepared = context.unprepared();
        prepared.provisioned = true;
        prepared.classification = crate::gh_shim::capture_speech_policy()
            .ok()
            .flatten()
            .map(|(policy, _, _)| policy);
        prepared.denial = Some(binding_unverifiable("start_binding_read_timeout"));
        prepared
    };
    let Some(question) = Question::new() else {
        return late();
    };
    let (answer, answered) = std::sync::mpsc::sync_channel(1);
    let asking = context.clone();
    let started = std::thread::Builder::new()
        .name("gh-bot-start".into())
        .spawn(move || {
            let _question = question;
            let _ = answer.send(asking.prepare_now(true));
        });
    if started.is_err() {
        return late();
    }
    answered
        .recv_timeout(LONGEST_WAIT)
        .unwrap_or_else(|_| late())
}

/// Ask who decides if that isn't known, at most once a minute. Returns at once.
pub fn learn_in_background(storage: &Path) {
    let Some(service) = lookup(storage) else {
        return;
    };
    let handle = service
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .map(|runtime| runtime.handle.clone());
    if let (Some(handle), Some(relay)) = (handle, service.relay()) {
        handle.spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            relay.describe_first(deadline).await;
        });
    }
}
