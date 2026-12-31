//! `shell.scan`: what a shell command would touch, without running it.
//!
//! The answer comes from the scan that `bash` makes before it asks a person
//! (see `bash_permissions::scan_report`). `docs/shell-scan.md` is the page for
//! module authors and says what each member means.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::access_policy::AccessOperation;
pub use crate::bash_permissions::scan_report::Shell;
use crate::bash_permissions::scan_report::{
    self, Command, Place, Reason, Report, Unreadable, MAX_ENTRIES,
};

pub const OPERATION: &str = "shell.scan";
/// The capability in AFT's manifest and the `format` of each reply.
pub const FORMAT: &str = "shell-scan/v1";
pub const MAX_COMMAND_BYTES: usize = 65_536;
/// How long one scan may run, and how long a call may wait for its turn.
pub const TIME_LIMIT: Duration = Duration::from_secs(2);

/// Why a call gets no scan: a code for the module, and a sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: &'static str,
}

const fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal { code, message }
}

const INVALID_PARAMS: Refusal = refusal(
    "invalid_params",
    "shell.scan takes command, and optionally project_root and cwd (absolute paths) and shell (posix or powershell)",
);
const COMMAND_TOO_LONG: Refusal =
    refusal("command_too_long", "the command is longer than 65536 bytes");
const SHELL_UNSUPPORTED: Refusal = refusal(
    "shell_unsupported",
    "AFT can't read commands for this shell on this computer",
);
pub const PROJECT_REQUIRED: Refusal = refusal(
    "project_required",
    "this connection has no project folder, so shell.scan can't tell inside from outside",
);
pub const BUSY: Refusal = refusal(
    "busy",
    "two scans of this module are running already; try again",
);

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum WantedShell {
    Posix,
    PowerShell,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    command: String,
    project_root: Option<PathBuf>,
    cwd: Option<PathBuf>,
    shell: Option<WantedShell>,
}

/// A request whose members are checked.
pub struct Request(Params);

impl Request {
    pub fn parse(params: Value) -> Result<Self, Refusal> {
        let params: Params = serde_json::from_value(params).map_err(|_| INVALID_PARAMS)?;
        if params.command.len() > MAX_COMMAND_BYTES {
            return Err(COMMAND_TOO_LONG);
        }
        if params.cwd.as_ref().is_some_and(|cwd| !cwd.is_absolute()) {
            return Err(INVALID_PARAMS);
        }
        Ok(Self(params))
    }

    pub fn project_root(&self) -> Option<&Path> {
        self.0.project_root.as_deref()
    }

    /// The shell to read the command for: the one it names, or the one that
    /// `bash` uses here.
    pub fn shell(&self) -> Result<Shell, Refusal> {
        let wanted = self.0.shell.as_ref().map(|shell| match shell {
            WantedShell::Posix => Shell::Posix,
            WantedShell::PowerShell => Shell::PowerShell,
        });
        scan_report::shell(wanted).ok_or(SHELL_UNSUPPORTED)
    }

    /// Scan the command for the project at `project` and write the reply.
    /// `protected` tells whether AFT refuses such an access to a path whatever
    /// a person allows. The scan stops after `time`.
    pub fn reply(
        &self,
        shell: Shell,
        project: &Path,
        time: Duration,
        protected: impl Fn(AccessOperation, &Path) -> bool,
    ) -> Result<Value, Refusal> {
        let cwd = self.cwd(project);
        // `protected` can look a path up, so this covers more than the scan.
        let _shares = scan_report::network_share_scope(project);
        let report = scan_report::scan(&self.0.command, project, cwd, shell, time);
        Ok(reply(&report.ok_or(SHELL_UNSUPPORTED)?, &protected))
    }

    /// The reply for a scan that didn't come back in time. The scan stops
    /// itself, but not while the system looks up a path, for example on a
    /// network folder that doesn't answer.
    pub fn unfinished_reply(&self, shell: Shell, project: &Path) -> Value {
        let report = Report {
            shell,
            project: project.to_owned(),
            cwd: self.cwd(project).to_owned(),
            commands: Vec::new(),
            outside: Vec::new(),
            inside: Vec::new(),
            unreadable: vec![Unreadable {
                reason: Reason::Limit,
                text: None,
            }],
        };
        reply(&report, &|_, _| false)
    }

    fn cwd<'a>(&'a self, project: &'a Path) -> &'a Path {
        self.0.cwd.as_deref().unwrap_or(project)
    }
}

fn reply(report: &Report, protected: &dyn Fn(AccessOperation, &Path) -> bool) -> Value {
    let refused = |place: &Place| {
        protected(place.operation, &place.path) || protected(place.operation, &place.leads_to)
    };
    let outside: Vec<Value> = report
        .outside
        .iter()
        .map(|place| entry(place, refused(place)))
        .collect();
    let mut inside = Vec::new();
    let mut full = false;
    for place in report.inside.iter().filter(|place| refused(place)) {
        if inside.len() == MAX_ENTRIES {
            full = true;
            break;
        }
        inside.push(entry(place, true));
    }
    let mut unreadable: Vec<Value> = report
        .unreadable
        .iter()
        .map(|part| {
            let mut entry = json!({ "reason": code(part.reason) });
            if let Some(text) = &part.text {
                entry["text"] = json!(text);
            }
            entry
        })
        .collect();
    let limit = json!({ "reason": code(Reason::Limit) });
    if full && !unreadable.contains(&limit) {
        unreadable.push(limit);
    }
    let mut reply = json!({
        "format": FORMAT,
        "shell": match report.shell {
            Shell::Posix => "posix",
            Shell::PowerShell => "powershell",
        },
        "project": report.project.to_string_lossy(),
        "cwd": report.cwd.to_string_lossy(),
        "readable": unreadable.is_empty(),
        "commands": report
            .commands
            .iter()
            .map(command)
            .collect::<Vec<_>>(),
        "outside": outside,
        "unreadable": unreadable,
    });
    if !inside.is_empty() {
        reply["inside"] = json!(inside);
    }
    reply
}

fn command(command: &Command) -> Value {
    let mut entry = json!({ "text": command.text });
    if let Some(argv) = &command.argv {
        entry["argv"] = json!(argv);
    }
    entry
}

fn entry(place: &Place, protected: bool) -> Value {
    let mut entry = json!({
        "path": place.path.to_string_lossy(),
        "access": match place.operation {
            AccessOperation::Read => "read",
            AccessOperation::Write => "write",
        },
        "of": if place.folder { "folder" } else { "path" },
    });
    if place.leads_to != place.path {
        entry["resolves_to"] = json!(place.leads_to.to_string_lossy());
    }
    if protected {
        entry["protected"] = json!(true);
    }
    entry
}

fn code(reason: Reason) -> &'static str {
    match reason {
        Reason::Dynamic => "dynamic",
        Reason::UnsupportedSyntax => "unsupported_syntax",
        Reason::TooComplex => "too_complex",
        Reason::StartsOtherShell => "starts_other_shell",
        Reason::Limit => "limit",
        Reason::Other => "other",
    }
}
