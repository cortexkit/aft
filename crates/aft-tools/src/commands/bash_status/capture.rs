use super::{AppContext, BgMode, BgTaskSnapshot};
use crate::{
    bash_background::persistence::{TaskArtifact, TaskPaths},
    capture::{self, Facts, Slot},
    protocol::BgTaskStatus,
};

pub struct BashStatusFacts {
    pub task_id: String,
    pub description: Option<String>,
    pub state: BgTaskStatus,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub exit_code: Option<i64>,
    pub mode: BgMode,
    pub command: Option<CapturedText>,
    /// The whole masked command when it is short enough for a record label,
    /// whatever the detail budget, so a row can show it under its line.
    pub record_command: Option<String>,
    pub output: Option<Window>,
    pub stderr: Option<Window>,
}

pub struct Window {
    pub start: u64,
    pub end: u64,
    pub text: Option<CapturedText>,
}

pub struct CapturedText {
    pub text: String,
    pub omitted_bytes: usize,
}

impl CapturedText {
    fn new(text: &str, limit: usize) -> Self {
        let mut end = text.len().min(limit);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            text: text[..end].to_owned(),
            omitted_bytes: text.len() - end,
        }
    }
}

pub(super) struct Pages<'a> {
    pub(super) task: &'a str,
    pub(super) session: &'a str,
    pub(super) disk_paths: Option<&'a TaskPaths>,
    slot: Option<Slot>,
    output: Option<Window>,
    stderr: Option<Window>,
}

impl<'a> Pages<'a> {
    pub(super) fn new(task: &'a str, session: &'a str, disk_paths: Option<&'a TaskPaths>) -> Self {
        Self {
            task,
            session,
            disk_paths,
            slot: capture::current(),
            output: None,
            stderr: None,
        }
    }

    pub(super) fn render(
        &self,
        ctx: &AppContext,
        artifact: TaskArtifact,
        start: u64,
        bytes: &[u8],
    ) -> (String, Option<String>) {
        ctx.bash_background().masked_status_page_with_display(
            self.task,
            artifact,
            start,
            bytes,
            self.slot.as_ref().map(|_| {
                (
                    self.session,
                    self.disk_paths.map(|paths| paths.dir.as_path()),
                )
            }),
        )
    }

    pub(super) fn record(
        &mut self,
        artifact: TaskArtifact,
        start: u64,
        end: u64,
        display: Option<&str>,
    ) {
        if let Some(slot) = &self.slot {
            let window = if artifact == TaskArtifact::Stderr {
                &mut self.stderr
            } else {
                &mut self.output
            };
            *window = Some(Window {
                start,
                end,
                text: display.map(|text| CapturedText::new(text, slot.detail_limit())),
            });
        }
    }

    pub(super) fn finish(self, snapshot: &mut BgTaskSnapshot, same_session: bool) {
        let Some(slot) = self.slot else {
            return;
        };
        let terminal = snapshot.info.status.is_terminal();
        // A fallback can find another session's task. Record its state without
        // copying its command or launch description unless ownership is known.
        slot.store(Facts::BashStatus(BashStatusFacts {
            task_id: snapshot.info.task_id.clone(),
            description: snapshot.description.take().filter(|_| same_session),
            state: snapshot.info.status.clone(),
            started_at: snapshot.info.started_at,
            finished_at: snapshot.finished_at.filter(|_| terminal),
            exit_code: snapshot.exit_code.filter(|_| terminal),
            mode: snapshot.info.mode.clone(),
            command: snapshot
                .display_command
                .as_deref()
                .filter(|_| same_session)
                .map(|text| CapturedText::new(text, slot.detail_limit())),
            record_command: capture::record_command(
                snapshot.display_command.as_deref().filter(|_| same_session),
            ),
            output: self.output,
            stderr: self.stderr,
        }));
    }
}
