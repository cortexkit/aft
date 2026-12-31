//! A sudo start uses the door queue but never an escape setting or saved grant.

use super::super::decision::{closed_argument, one_line};
use super::super::{
    check_directory,
    results::{InputWarning, StartAudit, StartOutcome, StartReason, Visibility},
    shims::trusted_sudo,
    shown_call,
    sudo_check::{self, Password},
    End, LaunchTarget, PreparedStart, ProgramIdentity,
};
use super::*;
use crate::local_secret::approval::{Approved, SudoDoorDisplay};
use crate::local_secret::cards::CardDb;
use crate::local_secret::refusal::{Program, Refusal, SudoShapeReason};
use crate::local_secret::{sudo, sudo_approval, sudo_shape};
use crate::secret::vault::Material;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

const NEEDS_PASSWORD: &str = "`sudo` needs a password here, and AFT can't ask for it. The person can turn on \"Sign-in cards\" in the settings of Agent Foundational Toolkit.";

#[derive(Clone)]
pub struct SudoOptions {
    sign_in: bool,
    fingerprint: bool,
    context: Option<(PathBuf, String)>,
    project_root: Option<PathBuf>,
    db: Option<CardDb>,
}

impl SudoOptions {
    /// Capture the approval identity while the admitted tool call is on the
    /// current thread; the door's socket handlers run on another runtime.
    pub fn for_call(sign_in: bool, project_root: Option<PathBuf>, db: Option<CardDb>) -> Self {
        Self {
            sign_in,
            fingerprint: sudo_check::fingerprint_available(),
            context: crate::secret::call_context::current_secret_consent_context(),
            project_root,
            db,
        }
    }
}

fn not_started(error: std::io::Error) -> Stop {
    crate::local_secret::program_door::decision::log_not_started("sudo", &error);
    Stop::Protocol
}

/// The texts of `Refusal` speak of `sudo` as the whole command. Here it may
/// stand in a script, and a shell has already put its arguments together.
fn shape_line(reason: SudoShapeReason) -> &'static str {
    use SudoShapeReason::*;
    match reason {
        NoCommand => "`sudo` has no command to run here. It didn't start.",
        UnsupportedOption => {
            "`sudo` didn't start, because AFT can use only its option `-u <account>`."
        }
        PreserveEnvironment | EnvironmentArgument | PrecedingAssignment => {
            "`sudo` didn't start, because AFT passes no variables to it."
        }
        LongerCommand | TimeoutWatchOrScript | VariablesOrSubstitutions => {
            "`sudo` didn't start, because AFT doesn't run a shell or a program such as `env` or `timeout` as the administrator. Put `sudo` in front of the program itself."
        }
    }
}

enum Next {
    Local,
    Consent { fingerprint: bool },
    Password,
    Refuse,
}

fn next(check: Password, open: bool, options: &SudoOptions) -> Next {
    match (check, open) {
        (Password::NotNeeded, true) => Next::Local,
        (Password::NotNeeded, false) => Next::Consent { fingerprint: false },
        _ if options.sign_in => Next::Password,
        _ if options.fingerprint => Next::Consent { fingerprint: true },
        // With no card available at Open, let sudo decide once without prompting.
        (Password::PlainListingWorked, true) => Next::Local,
        _ => Next::Refuse,
    }
}

pub(super) async fn adjudicate(
    registry: BgTaskRegistry,
    inputs: Arc<Inputs>,
    ask: Ask,
    options: Arc<SudoOptions>,
    start: Start,
    mut connection: Connection,
) -> super::super::Result<()> {
    let received_at = Instant::now();
    let (Some(task), Some(target)) = (task_for_start(&registry, &start), start.target.clone())
    else {
        return protocol(&mut connection).await;
    };
    let open = target.level == SandboxMode::Off;
    let pwd_check = start.request.open_sudo();
    let outside = inputs.environment.outside(&start, false);
    let checked = {
        let inputs = inputs.clone();
        let target = target.clone();
        tokio::task::spawn_blocking(move || {
            let request = &start.request;
            let executable = trusted_sudo(&target.session_id)
                .filter(|executable| executable == &target.executable)
                .ok_or(Stop::Protocol)?;
            let identity = ProgramIdentity::inspect(&executable).map_err(not_started)?;
            let raw: Vec<_> = request.arguments().map(OsString::from).collect();
            let key = CallKey::checked(
                request,
                start.descriptors.working_directory.as_fd(),
                outside.assignments(),
            )?;
            // Only Open accepts a supplied probe, and only for a local -k -n
            // start which it could already run itself. A sandbox never trusts it.
            let check = pwd_check.unwrap_or_else(|| {
                sudo_check::probe(
                    &executable,
                    &raw,
                    request.working_directory(),
                    Some(&outside.values),
                )
            });
            let shown = shown_call(request, outside.assignments())
                .map_err(|error| error.reason(request))?;
            let protected = closed_argument(request, &inputs.closed_to_escapes);
            Ok::<_, Stop>((start, outside, identity, raw, key, check, shown, protected))
        })
        .await
    };
    let (start, outside, identity, raw, key, check, shown, protected) = match checked {
        Ok(Ok(value)) => value,
        Ok(Err(reason)) => return send_reply(&mut connection, &Reply::Refused { reason }).await,
        Err(_) => return protocol(&mut connection).await,
    };
    let next = next(check, open, &options);
    if matches!(next, Next::Local) {
        return send_reply(&mut connection, &Reply::RunOpenSudo).await;
    }
    if let Some(reason) = protected {
        return send_reply(&mut connection, &Reply::Refused { reason }).await;
    }
    if matches!(next, Next::Refuse) {
        return refuse(&mut connection, NEEDS_PASSWORD.to_owned()).await;
    }
    let args: Vec<_> = raw
        .iter()
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    let command = match sudo_shape::parse_invocation(&args) {
        Ok(command) => command,
        Err(Refusal::SudoShapeRefused { reason }) => {
            return refuse(&mut connection, shape_line(reason).to_owned()).await
        }
        Err(error) => return refuse(&mut connection, error.render_for(Program::Sudo)).await,
    };
    if let Err(error) = sudo::validate_account(&command) {
        return refuse(&mut connection, error.render_for(Program::Sudo)).await;
    }
    let Some(turn) = target.queue.enter().await else {
        return refuse(&mut connection, QUEUE_FULL.to_owned()).await;
    };
    if let Some(answer) = turn.remembered(&key) {
        return negative(&mut connection, answer, &shown).await;
    }
    let slot = turn.card(registry.clone(), task.clone(), shown.clone());
    let reason = if matches!(next, Next::Password) {
        "password"
    } else {
        "sudo_consent"
    };
    tracing::info!(
        reason,
        duration_ms = received_at.elapsed().as_millis() as u64,
        "sudo asks the person before it starts"
    );
    match next {
        Next::Consent { fingerprint } => {
            let card = Card {
                command: shown.clone(),
                cwd: start.request.working_directory().to_owned(),
                shell: inputs.shell.clone(),
                level: target.level,
                background: inputs.background,
                reason: inputs
                    .description
                    .as_deref()
                    .map_or_else(String::new, |text| one_line(text, 160)),
                program: "sudo".into(),
                broad: &[],
                pin_changed: false,
                always: None,
                sudo_fingerprint: Some(fingerprint),
            };
            match ask(card, slot).await {
                CardAnswer::SudoConsent => {}
                CardAnswer::Negative(answer) => {
                    turn.remember(key, answer);
                    return negative(&mut connection, answer, &shown).await;
                }
                _ => return unavailable(&mut connection, &shown).await,
            }
            let result = tokio::task::spawn_blocking(move || {
                let result = (|| {
                    let prepared = PreparedStart::new(start, identity, outside)?
                        .sudo_arguments(!fingerprint, open);
                    inputs
                        .with_supervisor(|| {
                            registry.start_door_program(
                                &task,
                                prepared,
                                &connection,
                                &turn.queue.omitted,
                                StartAudit {
                                    reason: StartReason::RunOnce,
                                    received_at,
                                    report: None,
                                },
                            )
                        })
                        .map_err(not_started)
                })();
                (connection, result)
            })
            .await
            .map_err(|_| Refusal::SecretNotDelivered)?;
            connection = result.0;
            if let Err(reason) = result.1 {
                return send_reply(&mut connection, &Reply::Refused { reason }).await;
            }
            Ok(())
        }
        Next::Password => {
            let recorded = {
                let registry = registry.clone();
                let task = task.clone();
                tokio::task::spawn_blocking(move || registry.mark_door_password_request(&task))
                    .await
            };
            if !matches!(recorded, Ok(Ok(()))) {
                return unavailable(&mut connection, &shown).await;
            }
            let input_not_passed = input_not_passed_line(&command.command_words[0]);
            let unread_input = InputWarning::for_sudo(&command.command_words[0]);
            let approved =
                ask_password(&options, &inputs, &target, &start, command, &shown, slot).await;
            let (argv, approval) = match approved {
                Ok(approved) => approved,
                Err(Refusal::SecretDeclined { .. }) => {
                    turn.remember(key, NegativeAnswer::Declined);
                    return negative(&mut connection, NegativeAnswer::Declined, &shown).await;
                }
                Err(Refusal::SecretApprovalExpired { .. }) => {
                    turn.remember(key, NegativeAnswer::Expired);
                    return negative(&mut connection, NegativeAnswer::Expired, &shown).await;
                }
                Err(
                    error @ (Refusal::SecretRequestInvalid { .. } | Refusal::SecretCommandTooLong),
                ) => {
                    return refuse(&mut connection, error.render_for(Program::Sudo)).await;
                }
                Err(_) => return unavailable(&mut connection, &shown).await,
            };
            let notices = turn.queue.omitted.notices("sudo", outside.omitted());
            drop(turn);
            run_password(
                registry,
                task,
                start,
                target,
                argv,
                approval,
                identity,
                shown,
                input_not_passed,
                unread_input,
                notices,
                open,
                received_at,
                connection,
            )
            .await
        }
        Next::Local | Next::Refuse => unreachable!(),
    }
}

async fn refuse(connection: &mut Connection, line: String) -> super::super::Result<()> {
    send_reply(
        connection,
        &Reply::Refused {
            reason: Stop::Line { line },
        },
    )
    .await
}

async fn negative(
    connection: &mut Connection,
    answer: NegativeAnswer,
    shown: &str,
) -> super::super::Result<()> {
    match answer {
        NegativeAnswer::Declined => {
            send_reply(
                connection,
                &Reply::Declined {
                    line: format!("The person declined to run `{shown}`. It didn't start."),
                },
            )
            .await
        }
        NegativeAnswer::Expired => {
            refuse(
                connection,
                format!("Nobody answered the question about `{shown}` in time. It didn't start."),
            )
            .await
        }
    }
}

async fn unavailable(connection: &mut Connection, shown: &str) -> super::super::Result<()> {
    refuse(
        connection,
        format!("AFT couldn't ask the person about `{shown}`. It didn't start."),
    )
    .await
}

fn input_not_passed_line(command: &str) -> String {
    use std::borrow::Cow;
    let name = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str());
    let name = match name {
        Some(_) if matches!(aft_base::log_redact::aft_redactor(command), Cow::Owned(_)) => {
            "`(hidden)`".to_owned()
        }
        Some(name)
            if name
                .chars()
                .all(|ch| !ch.is_control() && !matches!(ch, '`' | '\u{2028}' | '\u{2029}')) =>
        {
            match aft_base::log_redact::aft_redactor(name) {
                Cow::Borrowed(_) => format!("`{name}`"),
                Cow::Owned(_) => "`(hidden)`".to_owned(),
            }
        }
        _ => "the command".to_owned(),
    };
    format!("AFT couldn't see that `sudo` started {name}, so it passed on no input and ended it.")
}

async fn ask_password(
    options: &SudoOptions,
    inputs: &Inputs,
    target: &LaunchTarget,
    start: &Start,
    command: sudo_shape::SudoCommand,
    shown: &str,
    slot: CardSlot,
) -> super::super::Result<(Vec<String>, Approved<Material>)> {
    use crate::local_secret::statement::{Undoable, MAX_SUDO_TEXT_BYTES};
    let db = options
        .db
        .clone()
        .ok_or(Refusal::SecretApprovalUnavailable)?;
    let authorization = target.scopes.authorization.stamp().clone();
    let lifetime = target.scopes.lifetime.stamp().clone();
    let cwd = start.request.working_directory();
    let description = inputs
        .description
        .as_deref()
        .map(|text| one_line(text, MAX_SUDO_TEXT_BYTES))
        .filter(|text| !text.trim().is_empty());
    let purpose = description
        .clone()
        .unwrap_or_else(|| "No reason given.".into());
    let mut end = purpose.len().min(MAX_SUDO_TEXT_BYTES);
    while !purpose.is_char_boundary(end) {
        end -= 1;
    }
    let plan = sudo_approval::SudoPlan {
        authorization,
        lifetime,
        project_root: options
            .project_root
            .clone()
            .unwrap_or_else(|| cwd.to_owned()),
        session: target.session_id.to_string(),
        argv: command.argv,
        account: command.account,
        workdir: cwd.to_string_lossy().into_owned(),
        folder: None,
        purpose: purpose[..end].to_owned(),
        expects: "Not specified.".into(),
        undoable: Undoable::Unknown,
    };
    let (mut broker, mut request) = {
        let _identity =
            crate::secret::call_context::install_identity(options.context.clone(), None);
        plan.broker(db)?
    };
    let slot = Arc::new(Mutex::new(slot));
    let filing = slot.clone();
    broker.context.task_id = Some(target.task_id.to_string());
    broker.context.approval_waits = Some(
        aft_net::local_secret::approval_wait::ApprovalWaits::observing_sudo_filings(move || {
            filing
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .filed();
        }),
    );
    request.door_display = Some(SudoDoorDisplay {
        command: shown.into(),
        description: description.map(|text| text[..end].to_owned()),
    });
    let approval = broker.sudo(request).await;
    slot.lock()
        .unwrap_or_else(|error| error.into_inner())
        .settled();
    Ok((plan.argv, approval?))
}

#[allow(clippy::too_many_arguments)]
async fn run_password(
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
    start: Start,
    target: LaunchTarget,
    argv: Vec<String>,
    approved: Approved<Material>,
    identity: ProgramIdentity,
    shown: String,
    input_not_passed: String,
    unread_input: InputWarning,
    notices: Vec<String>,
    open: bool,
    received_at: Instant,
    connection: Connection,
) -> super::super::Result<()> {
    let cwd = start.request.working_directory().to_owned();
    registry.set_local_secret_scrubbing(true);
    let mut stream = connection.duplicate_door_stream()?;
    let handoff = sudo::Handoff {
        argv,
        approved,
        registry: registry.clone(),
        session: target.session_id.to_string(),
        mask_scope: target.scopes.authorization.stamp().clone(),
    };
    let audit = StartAudit {
        reason: StartReason::RunOnce,
        received_at,
        report: None,
    };
    tokio::task::spawn_blocking(move || {
        use super::super::supervisor::reply;
        let mut started = false;
        let mut failure = None;
        let mut stop = Stop::Protocol;
        let result = registry.start_door_sudo(
            &task,
            &connection,
            &target.result_storage,
            &shown,
            if open {
                Visibility::Open
            } else {
                Visibility::OutsideSandbox
            },
            || {
                if trusted_sudo(&target.session_id).is_none_or(|path| path != target.executable)
                    || !identity.matches_current() {
                    stop = Stop::Line { line: "`sudo` changed after the person was asked, so it didn't start. Start it again to ask again.".into() };
                    sudo::discard(handoff);
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                let directory = match check_directory("sudo", &cwd, start.descriptors.working_directory.as_fd()) {
                    Ok(directory) => directory,
                    Err(reason) => {
                        stop = reason;
                        sudo::discard(handoff);
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                };
                sudo::start_at_door(
                    handoff,
                    sudo::StartIo {
                        workdir: &cwd,
                        session_dir: &task.paths.session_dir,
                        directory: Some(directory),
                        stdin: Some(start.descriptors.stdin.into()),
                        stdout: start.descriptors.stdout.into(),
                        stderr: start.descriptors.stderr.into(),
                        give_way: false,
                    },
                    &task.paths.task_id,
                    || {
                        reply(&mut stream, Reply::Started { shown_call: Some(shown.clone()), notices })?;
                        started = true;
                        Ok(())
                    },
                )
                .map_err(|error| {
                    failure = Some(error.render_for(Program::Sudo));
                    io::Error::other(error.code())
                })
            },
        );
        // The socket stays with the start even if the command's shell exits
        // before collecting its background job.
        drop(connection);
        let end = match result {
            Ok((mut child, finish)) => {
                let pid = child.id();
                let (status, stalled_input) = wait_for_sudo(&mut child, &stream);
                let input_stalled = stalled_input.is_some();
                if status.as_ref().is_none_or(|status| status.signal().is_some()) {
                    sudo::stop_door_input(pid);
                }
                let lost_input = sudo::finish_door_input(pid);
                let warning = (lost_input && !input_stalled && status.as_ref().is_some_and(|s| s.signal().is_none()))
                    .then_some(unread_input);
                finish(status.is_some(), warning);
                if let Some(error) = sudo::finish_capture(pid) {
                    failure = Some(error.render());
                }
                if status.is_none() {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                        // A root survivor may still be reading. Do not pass
                        // it an EOF in place of the input that was withheld.
                        drop(stalled_input);
                    });
                }
                audit.settle("sudo", StartOutcome::Executed);
                match (input_stalled, status) {
                    (true, _) => End::SudoInputNotPassed { line: input_not_passed },
                    (false, Some(status)) => status.signal().map_or_else(
                        || End::Exit {
                            code: status.code().unwrap_or(126),
                        },
                        |signal| End::Signal { signal },
                    ),
                    (false, None) => End::Exit { code: 126 },
                }
            }
            Err(_) => {
                audit.settle("sudo", StartOutcome::ApprovedNotExecuted);
                if !started {
                    return reply(&mut stream, Reply::Refused {
                        reason: failure.map_or(stop, |line| Stop::Line { line }),
                    });
                }
                End::Exit { code: 126 }
            }
        };
        reply(&mut stream, Reply::Ended { result: failure.map_or(end, |line| End::SudoRefused { line }) })
    })
    .await
    .map_err(|_| Refusal::SecretNotDelivered)?
    .map_err(|_| Refusal::SecretNotDelivered)
}

fn wait_for_sudo(
    child: &mut crate::posix_spawn::Child,
    client: &std::os::unix::net::UnixStream,
) -> (Option<std::process::ExitStatus>, Option<std::fs::File>) {
    let pid = child.id() as i32;
    let mut stop = None;
    let mut stalled_input = None;
    loop {
        if stalled_input.is_none() {
            stalled_input = sudo::take_stalled_input(child.id());
            if stalled_input.is_some() && stop.is_none() {
                unsafe { libc::kill(-pid, libc::SIGTERM) };
                stop = Some(Instant::now());
            }
        }
        match child.try_wait() {
            Ok(None) => {}
            result => return (result.ok().flatten(), stalled_input),
        }
        let mut signal: u8 = 0;
        // SAFETY: recv can write at most one byte to signal, without changing
        // the connection's read flags. The child PID cannot be reused until reaped.
        match unsafe {
            libc::recv(
                client.as_raw_fd(),
                (&raw mut signal).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        } {
            1 if super::super::client::FORWARDED.contains(&i32::from(signal)) => unsafe {
                libc::kill(-pid, i32::from(signal));
            },
            0 if stop.is_none() => {
                sudo::stop_door_input(child.id());
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
                stop = Some(Instant::now());
            }
            _ => {}
        }
        if stop.is_some_and(|stop| stop.elapsed() >= Duration::from_secs(2)) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            return (child.try_wait().ok().flatten(), stalled_input);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_check_chooses_one_card_and_only_falls_back_when_nobody_can_be_asked() {
        let mut options = SudoOptions {
            sign_in: false,
            fingerprint: false,
            context: None,
            project_root: None,
            db: None,
        };
        assert!(matches!(
            next(Password::PlainListingWorked, true, &options),
            Next::Local
        ));
        assert!(matches!(
            next(Password::PlainListingWorked, false, &options),
            Next::Refuse
        ));
        assert!(matches!(
            next(Password::Needed, true, &options),
            Next::Refuse
        ));
        for open in [true, false] {
            options.fingerprint = true;
            assert!(matches!(
                next(Password::PlainListingWorked, open, &options),
                Next::Consent { fingerprint: true }
            ));
            options.sign_in = true;
            assert!(matches!(
                next(Password::PlainListingWorked, open, &options),
                Next::Password
            ));
            options.sign_in = false;
        }
        assert!(matches!(
            next(Password::NotNeeded, true, &options),
            Next::Local
        ));
        assert!(matches!(
            next(Password::NotNeeded, false, &options),
            Next::Consent { fingerprint: false }
        ));
    }

    #[test]
    fn sudo_timeout_names_only_the_target_program() {
        assert_eq!(
            input_not_passed_line("/usr/bin/tee"),
            "AFT couldn't see that `sudo` started `tee`, so it passed on no input and ended it."
        );
        assert_eq!(input_not_passed_line("/bad\nname"), "AFT couldn't see that `sudo` started the command, so it passed on no input and ended it.");
    }
}
