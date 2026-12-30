//! Adjudicate a non-sudo start. The launch owner opens at most one card per
//! command and cancels open cards when the client or command ends.

use super::results::{OnceReport, StartAudit, StartReason};
use super::{check_directory, shown_call, EnvironmentSources, OmittedNames, OutsideEnvironment};
use super::{PreparedStart, ProgramIdentity, Reply, Request, Start, Stop};
use crate::bash_background::registry::{BgTask, SavedDoorGrants, SavedDoorStart};
use crate::bash_background::BgTaskRegistry;
use crate::config::{SandboxEscape, SandboxMode, SandboxProgramPolicy};
use crate::local_secret::helper::Connection;
use crate::sandbox_spawn::sandbox_escape::{has_forbidden_command_character, AlwaysPrograms};
use aft_base::project_permission::ProjectLookup;
use aft_db::asked_programs::{self, Broad, LoginDecision};
use aft_db::db::door_grants::{self, NewGrant};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Freeze these inputs for the command, not for the daemon. The closure test
/// must use the actual launcher profile (including aliases), not infer that a
/// path is closed just because the command pointed to it.
pub struct Classification<'a> {
    pub environment: &'a EnvironmentSources,
    pub policies: &'a BTreeMap<String, SandboxProgramPolicy>,
    pub home: &'a Path,
    pub closed_to_escapes: &'a [PathBuf],
    pub sandbox_closes: &'a (dyn Fn(&Path) -> bool + Sync),
}

pub enum ClassificationResult {
    Reply(Reply),
    Question(Box<Candidate>),
}

/// Compare real values, not the redacted rendering. The fields are deliberately
/// private and have no Debug implementation because they can hold credentials.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct CallKey {
    program: String,
    arguments: Vec<OsString>,
    folder: (u64, u64),
    assignments: Vec<(String, OsString)>,
}

impl CallKey {
    /// Also used by sudo consent: remembered answers compare the directory
    /// and real assignments, not their displayed paths or redacted values.
    pub fn checked<'a>(
        request: &Request,
        directory: BorrowedFd<'_>,
        assignments: impl IntoIterator<Item = (&'a str, &'a OsStr)>,
    ) -> Result<Self, Stop> {
        let program = request.program();
        let directory = check_directory(program, request.working_directory(), directory)?;
        let folder = directory.metadata().map_err(|_| Stop::Line {
            line: super::target::directory_line(program),
        })?;
        let mut assignments: Vec<_> = assignments
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        assignments.sort_unstable();
        Ok(Self {
            program: program.into(),
            arguments: request.arguments().map(OsStr::to_owned).collect(),
            folder: (folder.dev(), folder.ino()),
            assignments,
        })
    }
}

pub struct Candidate {
    start: Start,
    outside: OutsideEnvironment,
    key: CallKey,
    shown: String,
    received_at: Instant,
}

impl Classification<'_> {
    /// Do not queue inside answers. Call on blocking work: the login rules
    /// read metadata, and checking protected arguments and the working folder
    /// can resolve filesystem aliases.
    pub fn classify(&self, start: Start) -> ClassificationResult {
        let received_at = Instant::now();
        let report = |reason| log(start.request.program(), "inside", reason, received_at);
        let request = &start.request;
        let program = request.program();
        let row = asked_programs::lookup(program);
        let args: Vec<_> = request.arguments().map(OsStr::to_string_lossy).collect();
        if program == "sudo" {
            // Sudo needs its own trusted policy and must never reach this card.
            return ClassificationResult::Reply(refused(Stop::Protocol));
        }
        if !super::should_ask(program, &args, self.policies) {
            report("call_policy");
            return ClassificationResult::Reply(Reply::RunInside);
        }
        let cwd = request.working_directory();
        let pass_pointers = if let Some(row) = row {
            let names: BTreeSet<_> = self
                .environment
                .command_names()
                .into_iter()
                .chain(request.changed_names().map(OsStr::to_owned))
                .collect();
            let effective = names
                .iter()
                .filter_map(|name| Some((name.to_str()?, start.environment.get(name)?.as_deref())));
            let decision = row.login_decision(
                &args,
                effective,
                cwd,
                cfg!(target_os = "macos"),
                |path| path.exists() && (self.sandbox_closes)(path),
                |place| {
                    place.locations().any(|location| {
                        location
                            .paths(self.home, cwd, |key| {
                                start.environment.get(OsStr::new(key)).cloned().flatten()
                            })
                            .iter()
                            .any(|path| match std::fs::metadata(path) {
                                Ok(_) => true,
                                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                            })
                    })
                },
            );
            let inside_reason = match decision {
                LoginDecision::InsideCarrying => Some("carrying"),
                LoginDecision::InsidePointing => Some("pointing"),
                LoginDecision::InsideNoLogin => Some("no_login"),
                LoginDecision::AskWithPointers | LoginDecision::Ask => None,
            };
            if let Some(reason) = inside_reason {
                report(reason);
                return ClassificationResult::Reply(Reply::RunInside);
            }
            decision == LoginDecision::AskWithPointers
        } else {
            false
        };
        let outside = self.environment.outside(&start, pass_pointers);
        let prepared = (|| {
            let shown =
                shown_call(request, outside.assignments()).map_err(|e| e.reason(request))?;
            let key = CallKey::checked(
                request,
                start.descriptors.working_directory.as_fd(),
                outside.assignments(),
            )?;
            if let Some(reason) = closed_argument(request, self.closed_to_escapes) {
                return Err(reason);
            }
            Ok((key, shown))
        })();
        match prepared {
            Ok((key, shown)) => ClassificationResult::Question(Box::new(Candidate {
                start,
                outside,
                key,
                shown,
                received_at,
            })),
            Err(reason) => ClassificationResult::Reply(refused(reason)),
        }
    }
}

pub(super) fn closed_argument(request: &Request, places: &[PathBuf]) -> Option<Stop> {
    let targets = crate::bash_permissions::scan::literal_argv_targets(
        request.arguments().filter_map(OsStr::to_str),
        request.working_directory(),
    );
    let place = places.iter().find(|place| {
        // The shell scanner returns physical paths. A protected place may be
        // spelled through a platform alias such as /var on macOS.
        let identity = aft_base::policy_path::canonicalize_lenient(place);
        let identity = identity.as_deref().unwrap_or(place);
        targets
            .iter()
            .any(|target| aft_base::policy_path::contains_resolved(&target.path, identity))
    })?;
    // Show the protected place rather than its possibly sensitive spelling in argv.
    Some(Stop::Line {
        line: format!("'{}' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person.", one_line(&place.to_string_lossy(), usize::MAX)),
    })
}

pub struct Execution<'a> {
    pub registry: &'a BgTaskRegistry,
    pub task: &'a std::sync::Arc<BgTask>,
    pub grants: Option<SavedDoorGrants<'a>>,
    pub omitted: &'a OmittedNames,
    pub connection: &'a Connection,
    pub escape: SandboxEscape,
}

pub struct BashCardFields<'a> {
    pub shell: &'a Path,
    pub level: SandboxMode,
    pub background: bool,
    pub description: Option<&'a str>,
}

/// Only display-safe text crosses into the card adapter. The pending start
/// owns the real argv, environment and the executable identity instead.
#[derive(Clone)]
pub struct Card {
    pub command: String,
    pub cwd: PathBuf,
    pub shell: PathBuf,
    pub level: SandboxMode,
    pub background: bool,
    pub reason: String,
    pub program: String,
    pub broad: &'static [Broad],
    pub pin_changed: bool,
    pub always: Option<AlwaysPrograms>,
    /// Only sudo consent uses this flag; the sandbox-escape card never does.
    pub sudo_fingerprint: Option<bool>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum NegativeAnswer {
    Declined,
    Expired,
}

pub enum CardAnswer {
    SudoConsent,
    RunOnce {
        elicitation_id: String,
        report: Option<OnceReport>,
    },
    Always {
        elicitation_id: String,
        include_worktrees: bool,
    },
    Negative(NegativeAnswer),
    Unavailable,
}

pub enum Resolution {
    Reply {
        reply: Reply,
        remember: Option<NegativeAnswer>,
    },
    HandedOff,
}

fn not_started(program: &str, error: &std::io::Error) -> Resolution {
    log_not_started(program, error);
    resolved(refused(Stop::Protocol))
}

pub(super) fn log_not_started(program: &str, error: &std::io::Error) {
    tracing::warn!(program, error = %error, "a program could not be prepared for its start");
}

fn resolved(reply: Reply) -> Resolution {
    Resolution::Reply {
        reply,
        remember: None,
    }
}

pub enum DecisionStep {
    Resolved(Resolution),
    Card(Box<PendingStart>),
}

pub struct PendingStart {
    pub card: Card,
    prepared: PreparedStart,
    project_id: Option<String>,
    received_at: Instant,
}

impl Candidate {
    pub fn key(&self) -> &CallKey {
        &self.key
    }

    pub fn shown_call(&self) -> &str {
        &self.shown
    }

    /// Run only at the front of the command's queue, after retrieving any
    /// remembered answer for `key()`. Never reserve a saved approval while queued.
    pub fn decide(
        self,
        execution: &Execution<'_>,
        bash: BashCardFields<'_>,
        remembered: Option<NegativeAnswer>,
    ) -> DecisionStep {
        if let Some(answer) = remembered {
            log(&self.key.program, "refused", "remembered", self.received_at);
            return DecisionStep::Resolved(resolved(negative_line(answer, &self.shown)));
        }
        let Self {
            start,
            outside,
            key,
            shown: _,
            received_at,
        } = self;
        let program = key.program;
        let cwd = start.request.working_directory().to_path_buf();
        let Some(target) = start.target.as_ref() else {
            return DecisionStep::Resolved(resolved(refused(Stop::Protocol)));
        };
        let identity = match ProgramIdentity::inspect(&target.executable) {
            Ok(identity) => identity,
            Err(error) => return DecisionStep::Resolved(not_started(&program, &error)),
        };
        let mut prepared = match PreparedStart::new(start, identity, outside) {
            Ok(prepared) => prepared,
            Err(reason) => return DecisionStep::Resolved(resolved(refused(reason))),
        };
        let row = asked_programs::lookup(&program).map(|row| row.program);
        let offers_always = row.is_none_or(|row| row.offers_always());
        let privileged = row.is_some_and(|row| row.privileged);
        let mut pin_changed = false;
        if let Some(grants) = execution.grants.as_ref().filter(|_| offers_always) {
            match execution.registry.try_start_saved_door_program(
                execution.task,
                *grants,
                prepared,
                execution.connection,
                execution.omitted,
                received_at,
            ) {
                Ok(SavedDoorStart::HandedOff) => {
                    return DecisionStep::Resolved(Resolution::HandedOff);
                }
                Ok(SavedDoorStart::NotCovered {
                    start,
                    pin_changed: changed,
                }) => {
                    prepared = *start;
                    pin_changed = changed;
                }
                Err(error) => return DecisionStep::Resolved(not_started(&program, &error)),
            }
        }
        if !privileged && execution.escape == SandboxEscape::Allow {
            return DecisionStep::Resolved(execution.handoff(
                prepared,
                None,
                StartReason::Setting,
                received_at,
            ));
        }
        let offer = execution
            .grants
            .as_ref()
            .filter(|_| offers_always)
            .and_then(|grants| {
                if !matches!(grants.project, ProjectLookup::Resolved { .. })
                    || prepared.grant_pin().is_none()
                    || !grants
                        .db
                        .lock()
                        .is_ok_and(|conn| matches!(door_grants::writable_store(&conn), Ok(true)))
                {
                    return None;
                }
                let programs = BTreeSet::from([prepared.found_path().to_path_buf()]);
                Some((
                    AlwaysPrograms::for_project(grants.project_root, &programs)
                        .filter(AlwaysPrograms::is_valid)?,
                    grants.project.id().map(str::to_owned),
                ))
            });
        let (always, project_id) = offer.map_or((None, None), |(offer, project_id)| {
            (Some(offer), project_id)
        });
        let description = one_line(bash.description.unwrap_or_default(), 160);
        let card = Card {
            sudo_fingerprint: None,
            command: prepared.shown_call().into(),
            cwd,
            shell: bash.shell.into(),
            level: bash.level,
            background: bash.background,
            reason: if description.trim().is_empty() {
                String::new()
            } else {
                description
            },
            program: program.clone(),
            broad: row.map_or(&[], |row| row.broad),
            pin_changed,
            always,
        };
        log(
            &program,
            "question",
            if pin_changed { "pin_changed" } else { "ask" },
            received_at,
        );
        DecisionStep::Card(Box::new(PendingStart {
            card,
            prepared,
            project_id,
            received_at,
        }))
    }
}

impl PendingStart {
    /// The adapter must supply an answer to this card, not to an earlier start.
    /// Run on blocking work: an Always answer saves the executable identity
    /// taken before the question. An approved start is handed to the
    /// supervisor before returning.
    pub fn settle(self, execution: &Execution<'_>, answer: CardAnswer) -> Resolution {
        match answer {
            CardAnswer::RunOnce {
                elicitation_id,
                report,
            } if !elicitation_id.is_empty() => execution.handoff(
                self.prepared,
                report,
                StartReason::RunOnce,
                self.received_at,
            ),
            CardAnswer::Always {
                elicitation_id,
                include_worktrees,
            } if !elicitation_id.is_empty()
                && self
                    .card
                    .always
                    .as_ref()
                    .is_some_and(|offer| !include_worktrees || offer.worktrees.is_some()) =>
            {
                if let Some((grants, offer)) =
                    execution.grants.as_ref().zip(self.card.always.as_ref())
                {
                    let worktrees: Vec<_> = offer
                        .worktrees
                        .iter()
                        .flatten()
                        .filter(|_| include_worktrees)
                        .map(PathBuf::from)
                        .collect();
                    let pin = self.prepared.grant_pin().ok_or("no_checksum");
                    let saved = pin.and_then(|pin| {
                        let conn = grants.db.lock().map_err(|_| "database_lock")?;
                        door_grants::insert(
                            &conn,
                            &NewGrant {
                                project_root: Path::new(&offer.project_root),
                                project_id: self.project_id.as_deref(),
                                worktrees: &worktrees,
                                found_path: self.prepared.found_path(),
                                pin: &pin,
                                card_ref: &elicitation_id,
                            },
                        )
                        .map_err(|_| "database_write")
                    });
                    // The yes still counts for this start. The next one asks again.
                    if let Err(code) = saved {
                        tracing::warn!(
                            code,
                            program = %self.prepared.program(),
                            "an \"Always allow\" for a program could not be saved"
                        );
                    }
                }
                execution.handoff(self.prepared, None, StartReason::Always, self.received_at)
            }
            CardAnswer::Negative(answer) => {
                let reason = match answer {
                    NegativeAnswer::Declined => "declined",
                    NegativeAnswer::Expired => "expired",
                };
                log(self.prepared.program(), "refused", reason, self.received_at);
                Resolution::Reply {
                    reply: negative_line(answer, &self.card.command),
                    remember: Some(answer),
                }
            }
            _ => {
                log(
                    self.prepared.program(),
                    "refused",
                    "approval_unavailable",
                    self.received_at,
                );
                resolved(refused(Stop::Line {
                    line: format!(
                        "AFT couldn't ask the person about `{}`. It didn't start.",
                        self.card.command
                    ),
                }))
            }
        }
    }
}

impl Execution<'_> {
    fn handoff(
        &self,
        prepared: PreparedStart,
        report: Option<OnceReport>,
        reason: StartReason,
        received_at: Instant,
    ) -> Resolution {
        let audit = StartAudit {
            reason,
            received_at,
            report,
        };
        let program = prepared.program().to_owned();
        match self.registry.start_door_program(
            self.task,
            prepared,
            self.connection,
            self.omitted,
            audit,
        ) {
            Ok(()) => Resolution::HandedOff,
            Err(error) => not_started(&program, &error),
        }
    }
}

pub(super) fn one_line(text: &str, limit: usize) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .filter(|ch| !has_forbidden_command_character(ch.encode_utf8(&mut [0; 4])))
        .take(limit)
        .collect()
}

fn negative_line(answer: NegativeAnswer, shown: &str) -> Reply {
    match answer {
        NegativeAnswer::Declined => Reply::Declined {
            line: format!(
                "The person declined to run `{shown}` outside the sandbox. It didn't start."
            ),
        },
        NegativeAnswer::Expired => refused(Stop::Line {
            line: format!("Nobody answered the question about `{shown}` in time. It didn't start."),
        }),
    }
}

fn refused(reason: Stop) -> Reply {
    Reply::Refused { reason }
}

fn log(program: &str, decision: &'static str, reason: &'static str, started: Instant) {
    tracing::info!(
        program,
        decision,
        reason,
        duration_ms = started.elapsed().as_millis() as u64,
        "the start of a program was decided"
    );
}
