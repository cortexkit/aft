//! Durable evidence of individual starts. Report ownership is process-local.

use super::display::{quote, MAX_SHOWN_CHARACTERS};
use crate::bash_background::persistence::randomized_atomic_replace;
use crate::sandbox_spawn::sandbox_escape::has_forbidden_command_character;
use aft_base::pinned_dir::PinnedDir;
use aft_base::task_temp_reads::validate_task_id;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(crate) const ROOT: &str = "door-results";
const MAX_FILE_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartOutcome {
    Executed,
    ApprovedNotExecuted,
    OutcomeUnknown,
}

impl StartOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Executed => "executed",
            Self::ApprovedNotExecuted => "approved_not_executed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

#[derive(Clone, Copy)]
pub enum StartReason {
    Saved,
    Setting,
    RunOnce,
    Always,
}

pub struct StartAudit {
    pub reason: StartReason,
    pub received_at: Instant,
    pub report: Option<OnceReport>,
}

impl StartAudit {
    pub(crate) fn settle(self, program: &str, outcome: StartOutcome) {
        let reason = match self.reason {
            StartReason::Saved => "saved",
            StartReason::Setting => "setting",
            StartReason::RunOnce => "run_once",
            StartReason::Always => "always",
        };
        tracing::info!(
            program,
            decision = outcome.as_str(),
            reason,
            duration_ms = self.received_at.elapsed().as_millis() as u64,
            "a program that needs a decision has ended or did not start"
        );
        if let Some(report) = self.report {
            report.finish(outcome);
        }
    }
}

/// A report is owned by the daemon that observed the answer. It is consumed by
/// the first start outcome, or by a drop before successful handoff.
pub struct OnceReport(Option<Box<dyn FnOnce(StartOutcome) + Send>>);

impl OnceReport {
    pub fn new(send: impl FnOnce(StartOutcome) + Send + 'static) -> Self {
        Self(Some(Box::new(send)))
    }

    pub(crate) fn finish(mut self, outcome: StartOutcome) {
        if let Some(send) = self.0.take() {
            send(outcome);
        }
    }
}

impl Drop for OnceReport {
    fn drop(&mut self) {
        if let Some(send) = self.0.take() {
            send(StartOutcome::ApprovedNotExecuted);
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    OutsideSandbox,
    Open,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartResult {
    pub task_id: String,
    pub start_id: String,
    pub shown_call: String,
    pub visibility: Visibility,
    pub outcome: StartOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_warning: Option<InputWarning>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputWarning {
    name: Option<String>,
}

impl InputWarning {
    pub(super) fn for_sudo(command: &str) -> Self {
        use std::borrow::Cow;
        let name = Path::new(command)
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| {
                valid_target(name)
                    && matches!(
                        aft_base::log_redact::aft_redactor(command),
                        Cow::Borrowed(_)
                    )
                    && matches!(aft_base::log_redact::aft_redactor(name), Cow::Borrowed(_))
            });
        Self {
            name: name.map(str::to_owned),
        }
    }

    pub(crate) fn line(&self) -> String {
        let (target, call) = self
            .name
            .as_deref()
            .filter(|name| valid_target(name))
            .map_or_else(
                || ("the command".into(), "sudo …".into()),
                |name| (format!("`{name}`"), format!("sudo {} …", quote(name))),
            );
        format!("`sudo` took input that {target} didn't read, so the rest of this command may be missing it. Give it none: `{call} < /dev/null`.")
    }
}

fn valid_target(name: &str) -> bool {
    name.len() <= 255 && !name.starts_with('-') && !name.contains(['`', '/']) && valid_shown(name)
}

impl StartResult {
    pub fn reply_line(&self) -> Option<String> {
        if !valid_shown(&self.shown_call) || self.visibility == Visibility::Open {
            return None;
        }
        let call = &self.shown_call;
        match self.outcome {
            StartOutcome::Executed => Some(format!("Ran outside the sandbox: `{call}`.")),
            StartOutcome::ApprovedNotExecuted => None,
            StartOutcome::OutcomeUnknown => Some(format!(
                "AFT lost contact with `{call}`. Its result isn't known, and it may still run."
            )),
        }
    }
}

fn open_or_create(parent: &PinnedDir, name: &OsStr) -> io::Result<PinnedDir> {
    match parent.open_dir_at(name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => match parent.create_dir_at(name) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => parent.open_dir_at(name),
            result => result,
        },
        result => result,
    }
}

pub(crate) fn prepare_root(storage: &Path) -> io::Result<PathBuf> {
    let storage = PinnedDir::open(&storage.canonicalize()?)?;
    Ok(open_or_create(&storage, OsStr::new(ROOT))?
        .path()
        .to_owned())
}

fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_shown(shown: &str) -> bool {
    !shown.is_empty()
        && shown.chars().count() <= MAX_SHOWN_CHARACTERS
        && !shown.contains(['\n', '\r', '\t', '\u{2028}', '\u{2029}'])
        && !has_forbidden_command_character(shown)
}

/// AFT supplies the storage and IDs, never the sandbox's request. Commands at
/// the Open sandbox level and programs approved to run outside can write here.
/// These files are for reporting only, never for authorizing another operation.
#[derive(Clone, Deserialize, Serialize)]
pub struct ResultSlot {
    directory: PathBuf,
    task_id: String,
    start_id: String,
    visibility: Visibility,
}

impl ResultSlot {
    pub fn new(
        storage: &Path,
        task_id: &str,
        start_id: &str,
        visibility: Visibility,
    ) -> io::Result<Self> {
        validate_task_id(task_id)?;
        if !valid_id(start_id) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = PinnedDir::open(&prepare_root(storage)?)?;
        let directory = open_or_create(&root, OsStr::new(task_id))?
            .path()
            .to_owned();
        Ok(Self {
            directory,
            task_id: task_id.into(),
            start_id: start_id.into(),
            visibility,
        })
    }

    pub fn write(&self, shown_call: &str, outcome: StartOutcome) -> io::Result<()> {
        self.write_with_input_warning(shown_call, outcome, None)
    }

    pub(crate) fn write_with_input_warning(
        &self,
        shown_call: &str,
        outcome: StartOutcome,
        input_warning: Option<InputWarning>,
    ) -> io::Result<()> {
        if !valid_id(&self.start_id) || !valid_shown(shown_call) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let directory = PinnedDir::open(&self.directory)?;
        let name = OsStr::new(&self.start_id);
        match directory.open_file(name, false) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        }
        let record = StartResult {
            task_id: self.task_id.clone(),
            start_id: self.start_id.clone(),
            shown_call: shown_call.into(),
            visibility: self.visibility,
            outcome,
            input_warning,
        };
        randomized_atomic_replace(&directory, name, &serde_json::to_vec(&record)?)
    }

    #[cfg(test)]
    fn read(&self) -> Option<StartResult> {
        let directory = PinnedDir::open(&self.directory).ok()?;
        read_one(&directory, &self.task_id, &self.start_id)
            .filter(|r| r.visibility == self.visibility)
    }
}

fn read_one(directory: &PinnedDir, task_id: &str, start_id: &str) -> Option<StartResult> {
    let read = || -> io::Result<StartResult> {
        let file = directory.open_file(OsStr::new(start_id), false)?;
        if file.metadata()?.len() > MAX_FILE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let record: StartResult = serde_json::from_reader(file.take(MAX_FILE_BYTES))?;
        if record.task_id != task_id
            || record.start_id != start_id
            || !valid_shown(&record.shown_call)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(record)
    };
    match read() {
        Ok(record) => Some(record),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            tracing::warn!("an invalid result of a started program was ignored");
            None
        }
    }
}

pub fn read_results(storage: &Path, task_id: &str) -> Vec<StartResult> {
    let open = || {
        validate_task_id(task_id)?;
        let storage = PinnedDir::open(&storage.canonicalize()?)?;
        storage
            .open_dir_at(OsStr::new(ROOT))?
            .open_dir_at(OsStr::new(task_id))
    };
    let Ok(directory) = open() else {
        return Vec::new();
    };
    let Ok(entries) = directory.unix_entries() else {
        return Vec::new();
    };
    let mut records: Vec<_> = entries
        .flatten()
        .filter_map(|(name, _)| {
            let start_id = name.to_str().filter(|id| valid_id(id))?;
            read_one(&directory, task_id, start_id)
        })
        .collect();
    records.sort_unstable_by(|a, b| a.start_id.cmp(&b.start_id));
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_report_sends_the_observed_outcome_or_refusal_on_drop() {
        let (tx, rx) = std::sync::mpsc::channel();
        for outcome in [
            StartOutcome::Executed,
            StartOutcome::ApprovedNotExecuted,
            StartOutcome::OutcomeUnknown,
        ] {
            let tx = tx.clone();
            OnceReport::new(move |actual| tx.send(actual).unwrap()).finish(outcome);
            assert_eq!(rx.try_recv().unwrap(), outcome);
            assert!(rx.try_recv().is_err());
        }
        drop(OnceReport::new(move |actual| tx.send(actual).unwrap()));
        assert_eq!(
            rx.into_iter().collect::<Vec<_>>(),
            [StartOutcome::ApprovedNotExecuted]
        );
    }

    #[test]
    fn program_door_results_ignore_incomplete_and_mismatched_files_and_hide_open() {
        let storage = tempfile::tempdir().unwrap();
        let task = "bash-0123456789abcdef";
        let outside = ResultSlot::new(
            storage.path(),
            task,
            "0000000000000001",
            Visibility::OutsideSandbox,
        )
        .unwrap();
        let open =
            ResultSlot::new(storage.path(), task, "0000000000000002", Visibility::Open).unwrap();
        outside
            .write("AWS_PROFILE=(hidden) aws s3", StartOutcome::Executed)
            .unwrap();
        open.write("sudo id", StartOutcome::Executed).unwrap();
        assert_eq!(
            open.write("sudo date", StartOutcome::Executed)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        let mut bad = outside.read().unwrap();
        bad.task_id = "bash-ffffffffffffffff".into();
        bad.start_id = "0000000000000003".into();
        std::fs::write(
            outside.directory.join(&bad.start_id),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();
        bad.task_id = task.into();
        let duplicate = serde_json::to_vec(&outside.read().unwrap()).unwrap();
        std::fs::write(outside.directory.join("0000000000000004"), duplicate).unwrap();
        std::fs::write(outside.directory.join("0000000000000005"), b"{").unwrap();
        std::fs::write(
            outside.directory.join(".temporary"),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();

        let recovered = read_results(storage.path(), task);
        assert_eq!(recovered.len(), 2);
        assert_eq!(
            recovered[0].reply_line().as_deref(),
            Some("Ran outside the sandbox: `AWS_PROFILE=(hidden) aws s3`.")
        );
        assert_eq!(recovered[1].shown_call, "sudo id");
        assert!(recovered[1].reply_line().is_none());
    }

    #[test]
    fn program_door_results_report_token_is_consumed_on_handoff_or_cancellation() {
        let (send, receive) = std::sync::mpsc::channel();
        let next = || {
            let send = send.clone();
            OnceReport::new(move |outcome| send.send(outcome).unwrap())
        };
        drop(next());
        next().finish(StartOutcome::Executed);
        next().finish(StartOutcome::OutcomeUnknown);
        assert_eq!(
            receive.try_iter().collect::<Vec<_>>(),
            [
                StartOutcome::ApprovedNotExecuted,
                StartOutcome::Executed,
                StartOutcome::OutcomeUnknown,
            ]
        );
    }
}
