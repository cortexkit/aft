use super::{
    read_reply, shown_call, write_request, End, Environment, Reply, Request, Stop, WriteError,
};
use aft_db::asked_programs::{self, ProgramEntry};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

pub(super) const REFUSED: i32 = 126;
pub(super) const FORWARDED: [libc::c_int; 4] =
    [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// Prepared by the task launcher. Environment overrides can describe the call
/// but cannot choose the program, its real executable or which door it uses.
pub struct ClientLaunch {
    pub program: String,
    pub executable: PathBuf,
    pub endpoint: PathBuf,
    pub initial: Environment,
    pub command_names: BTreeSet<OsString>,
    pub inside: bool,
    pub no_login: bool,
    pub open: bool,
}

/// Run as the shim process, not in the agent daemon. On an inside answer this
/// replaces the shim; otherwise it returns the child's code or dies by its signal.
pub fn run_client(launch: &ClientLaunch, arguments: Vec<OsString>) -> i32 {
    run(
        launch,
        arguments,
        launch.initial.keys(),
        |name, value| launch.initial.get(name).is_some_and(|v| v == value),
        None,
        false,
        |launch, args| Some(exec_inside(launch, args)),
    )
    .unwrap_or(REFUSED)
}

pub(super) fn run<'a>(
    launch: &ClientLaunch,
    arguments: Vec<OsString>,
    initial_names: impl Iterator<Item = &'a OsString>,
    same_value: impl Fn(&OsStr, &OsStr) -> bool,
    suppressed: Option<&str>,
    from_shell: bool,
    inside: impl Fn(&ClientLaunch, &[OsString]) -> Option<i32>,
) -> Option<i32> {
    let rule = asked_programs::lookup(&launch.program);
    let words: Vec<_> = arguments.iter().map(|arg| arg.to_string_lossy()).collect();
    // Scripts start with this to forget an earlier sign-in. Outside the level Open
    // AFT asks at every start, so there is none.
    if launch.program == "sudo" && !launch.open && only_forgets_sign_in(&words) {
        return Some(0);
    }
    if launch.program != "sudo"
        && !rule.map_or_else(
            || !asked_programs::harmless_call(&words, false),
            |rule| {
                suppressed.map_or_else(
                    || rule.asks_for_call(&words),
                    |word| super::shim_policy::asks(rule, &words, word),
                )
            },
        )
    {
        return inside(launch, &arguments);
    }
    // The shim's exec shell supplies these names, not the command that called it.
    let from_command = |name: &OsStr| {
        // macOS sets this one in every program that uses its text functions.
        name != OsStr::new("__CF_USER_TEXT_ENCODING")
            && (!from_shell
                || !matches!(
                    name.to_str(),
                    Some(
                        "_" | "SHLVL"
                            | "PWD"
                            | "OLDPWD"
                            | super::shims::GH_MANIFEST_ENV
                            | crate::gh_shim_paths::GH_SHIMS_DIR_ENV
                    )
                ))
    };
    let current: Environment = std::env::vars_os()
        .filter(|(name, _)| from_command(name))
        .collect();
    let fallback = || {
        if may_fall_back_with(launch, rule, &words, &current, &same_value) {
            inside(launch, &arguments)
        } else {
            notice(&format!("`{}` didn't start, because this command can't ask the person any more. Start it in a new command.", launch.program));
            Some(REFUSED)
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(_) => {
            notice(&super::target::directory_line(&launch.program));
            return Some(REFUSED);
        }
    };
    let directory = match super::target::open_directory(OsStr::new(".")) {
        Ok(directory) => directory,
        Err(_) => {
            notice(&super::target::directory_line(&launch.program));
            return Some(REFUSED);
        }
    };
    let mut request = Request::from_comparison(
        launch.program.clone(),
        arguments.clone(),
        cwd.into_os_string(),
        initial_names.filter(|name| from_command(name)),
        &current,
        &same_value,
    );
    if let Err(error) = shown_call(&request, []) {
        return Some(refuse(&request, error.reason(&request)));
    }
    if launch.open && launch.program == "sudo" {
        let password = open_sudo_path(launch).map_or(super::sudo_check::Password::Needed, |path| {
            super::sudo_check::probe(path, &arguments, request.working_directory(), None)
        });
        request.set_open_sudo(password);
    }
    let Ok(stream) = UnixStream::connect(&launch.endpoint) else {
        return fallback();
    };
    let input = io::stdin();
    let output = io::stdout();
    let error = io::stderr();
    match write_request(
        &stream,
        &request,
        [
            input.as_fd(),
            output.as_fd(),
            error.as_fd(),
            directory.as_fd(),
        ],
    ) {
        Ok(()) => {}
        Err(WriteError::Refused(stop)) => return Some(refuse(&request, stop)),
        Err(WriteError::Transport(_)) => return fallback(),
    }
    let Ok(signals) = Relay::install(&stream) else {
        return Some(REFUSED);
    };
    match follow_replies(&stream, &request) {
        Outcome::Unavailable => {
            drop(signals);
            fallback()
        }
        Outcome::Inside => {
            drop(signals);
            if launch.program == "sudo" {
                Some(REFUSED)
            } else {
                inside(launch, &arguments)
            }
        }
        Outcome::OpenSudo => {
            drop(signals);
            if let Some(path) = open_sudo_path(launch) {
                // This reply is never an outside start. Sudo still enforces the
                // account's policy and cannot ask for a password with -n.
                let _ = Command::new(path)
                    .args(["-k", "-n"])
                    .args(&arguments)
                    .exec();
            }
            Some(REFUSED)
        }
        Outcome::Exit(code) => Some(code),
        Outcome::Signal(signal) => {
            drop(signals);
            Some(exit_by_signal(signal))
        }
    }
}

fn open_sudo_path(launch: &ClientLaunch) -> Option<&std::path::Path> {
    if launch.program != "sudo" || !launch.open {
        return None;
    }
    let system = std::path::Path::new(crate::local_secret::sudo_shape::SUDO_PATH);
    #[cfg(feature = "test-support")]
    if launch.executable != system && launch.executable.is_absolute() {
        // Tests can provide a stand-in without editing system sudoers.
        return Some(&launch.executable);
    }
    crate::local_secret::sudo::trusted_binary().then_some(system)
}

#[cfg(test)]
fn may_fall_back(
    launch: &ClientLaunch,
    rule: Option<ProgramEntry>,
    words: &[impl AsRef<str>],
    current: &Environment,
) -> bool {
    may_fall_back_with(launch, rule, words, current, |name, value| {
        launch.initial.get(name).is_some_and(|v| v == value)
    })
}

fn may_fall_back_with(
    launch: &ClientLaunch,
    rule: Option<ProgramEntry>,
    words: &[impl AsRef<str>],
    current: &Environment,
    same_value: impl Fn(&OsStr, &OsStr) -> bool,
) -> bool {
    if matches!(launch.program.as_str(), "sudo" | "su" | "doas" | "pkexec") {
        return false;
    }
    if launch.inside {
        return true;
    }
    let Some(rule) = rule else { return false };
    let set = || {
        current.iter().filter_map(|(name, value)| {
            (launch.command_names.contains(name) || !same_value(name, value))
                .then(|| name.to_str())
                .flatten()
        })
    };
    set().any(|name| rule.program.env.is_carrying(name))
        || (launch.no_login
            && !rule.is_sign_in(words)
            && !rule.needs_own_namespace(words)
            && !current
                .keys()
                .filter_map(|name| name.to_str())
                .any(|name| rule.program.pointing_kind(name).is_some()))
}

fn only_forgets_sign_in(words: &[impl AsRef<str>]) -> bool {
    matches!(words, [word] if matches!(
        word.as_ref(),
        "-k" | "-K" | "--reset-timestamp" | "--remove-timestamp"
    ))
}

pub(super) fn exec_inside(launch: &ClientLaunch, arguments: &[OsString]) -> i32 {
    if launch.executable.is_absolute() {
        let _ = Command::new(&launch.executable).args(arguments).exec();
    }
    REFUSED
}

#[derive(Debug, Eq, PartialEq)]
enum Outcome {
    Unavailable,
    Inside,
    OpenSudo,
    Exit(i32),
    Signal(i32),
}

fn follow_replies(stream: &UnixStream, request: &Request) -> Outcome {
    match read_reply(stream) {
        Ok(Reply::Received) => {}
        Ok(Reply::Refused { reason }) => return Outcome::Exit(refuse(request, reason)),
        _ => return Outcome::Unavailable,
    }
    match read_reply(stream) {
        Ok(Reply::RunInside) => Outcome::Inside,
        Ok(Reply::RunOpenSudo) => Outcome::OpenSudo,
        Ok(Reply::Refused { reason }) => Outcome::Exit(refuse(request, reason)),
        Ok(Reply::Declined { line }) => {
            notice(&line);
            Outcome::Exit(REFUSED)
        }
        Ok(Reply::Started {
            shown_call,
            notices,
        }) => {
            for line in notices {
                notice(&line);
            }
            match read_reply(stream) {
                Ok(Reply::Ended {
                    result: End::Exit { code },
                }) => Outcome::Exit(code),
                Ok(Reply::Ended {
                    result: End::Signal { signal },
                }) => Outcome::Signal(signal),
                Ok(Reply::Ended {
                    result: End::SudoInputNotPassed { line } | End::SudoRefused { line },
                }) => {
                    notice(&line);
                    Outcome::Exit(REFUSED)
                }
                _ => {
                    let call = shown_call.as_deref().unwrap_or_else(|| request.program());
                    notice(&format!("AFT lost contact with `{call}`. Its result isn't known, and it may still run."));
                    Outcome::Exit(REFUSED)
                }
            }
        }
        _ => {
            notice(&format!(
                "AFT restarted while `{}` waited for the person. It didn't start.",
                request.program()
            ));
            Outcome::Exit(REFUSED)
        }
    }
}

fn refuse(request: &Request, reason: Stop) -> i32 {
    match reason {
        // The reason is in AFT's log.
        Stop::Protocol => notice(&format!(
            "AFT couldn't start `{}`. It didn't run.",
            request.program()
        )),
        Stop::TooLong => notice(&super::too_long_line(request)),
        Stop::Line { line } => notice(&line),
    }
    REFUSED
}

fn notice(line: &str) {
    let line = line.replace(
        |ch: char| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'),
        " ",
    );
    let _ = writeln!(io::stderr().lock(), "aft: {line}");
}

static RELAY_FD: AtomicI32 = AtomicI32::new(-1);

struct Relay(Vec<(i32, libc::sigaction)>);

impl Relay {
    fn install(stream: &UnixStream) -> io::Result<Self> {
        RELAY_FD
            .compare_exchange(-1, stream.as_raw_fd(), Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| io::ErrorKind::AlreadyExists)?;
        let mut relay = Self(Vec::new());
        for signal in FORWARDED {
            // SAFETY: sigaction initializes old; the handler only uses an atomic
            // and async-signal-safe send, and the stream outlives the handlers.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut old = std::mem::zeroed();
                action.sa_sigaction = relay_signal as *const () as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, &mut old) != 0 {
                    return Err(io::Error::last_os_error());
                }
                relay.0.push((signal, old));
            }
        }
        Ok(relay)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        for (signal, action) in &self.0 {
            // SAFETY: action is the disposition returned by sigaction above.
            unsafe {
                libc::sigaction(*signal, action, std::ptr::null_mut());
            }
        }
        RELAY_FD.store(-1, Ordering::SeqCst);
    }
}

extern "C" fn relay_signal(signal: libc::c_int) {
    let fd = RELAY_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        // SAFETY: send does not retain the pointer to this byte or block the shim.
        unsafe {
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let previous = *errno;
            libc::send(
                fd,
                (&raw const byte).cast(),
                1,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            );
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                *errno = previous;
            }
        }
    }
}

fn exit_by_signal(signal: i32) -> i32 {
    if !(1..128).contains(&signal) {
        return REFUSED;
    }
    // SAFETY: Restore the normal disposition and unblock this signal in the
    // current thread, so waitpid sees the signal itself instead of an exit code.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        if libc::sigaddset(&mut set, signal) != 0 {
            return REFUSED;
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(signal);
    }
    REFUSED
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(program: &str) -> ClientLaunch {
        ClientLaunch {
            program: program.into(),
            executable: "/bin/false".into(),
            endpoint: "/does-not-exist".into(),
            initial: Environment::new(),
            command_names: BTreeSet::new(),
            inside: false,
            no_login: false,
            open: false,
        }
    }

    #[test]
    fn forgetting_the_sudo_sign_in_needs_no_question() {
        for words in [["-k"], ["-K"], ["--reset-timestamp"]] {
            assert!(only_forgets_sign_in(&words));
        }
        assert!(!only_forgets_sign_in(&["-k", "id"]));
        assert!(!only_forgets_sign_in(&["-v"]));
        assert!(!only_forgets_sign_in(&[""; 0]));
    }

    #[test]
    fn absent_door_only_allows_the_documented_inside_cases() {
        let mut launch = client("vercel");
        let vercel = asked_programs::lookup("vercel");
        let empty = Environment::new();
        let current = [("VERCEL_TOKEN".into(), "unchanged from AFT".into())].into();
        assert!(!may_fall_back(&launch, vercel, &["deploy"], &empty));
        assert!(may_fall_back(&launch, vercel, &["deploy"], &current));
        launch.initial = current.clone();
        assert!(!may_fall_back(&launch, vercel, &["deploy"], &current));
        launch.command_names.insert("VERCEL_TOKEN".into());
        assert!(may_fall_back(&launch, vercel, &["deploy"], &current));
        assert!(!may_fall_back(&launch, vercel, &["deploy"], &empty));
        launch.no_login = true;
        assert!(may_fall_back(&launch, vercel, &["deploy"], &empty));
        assert!(!may_fall_back(&launch, vercel, &["login"], &empty));

        let mut launch = client("kubectl");
        let kubectl = asked_programs::lookup("kubectl");
        launch.no_login = true;
        let pointer = [("KUBECONFIG".into(), "".into())].into();
        assert!(!may_fall_back(&launch, kubectl, &["get"], &pointer));
        launch.inside = true;
        assert!(may_fall_back(&launch, kubectl, &["get"], &pointer));
        launch.program = "sudo".into();
        assert!(!may_fall_back(
            &launch,
            asked_programs::lookup("sudo"),
            &["whoami"],
            &empty
        ));
    }

    #[test]
    fn buildah_does_not_fall_back_inside_for_calls_that_create_a_linux_namespace() {
        let mut launch = client("buildah");
        launch.no_login = true;
        let rule = asked_programs::lookup("buildah");
        let empty = Environment::new();
        assert_eq!(
            may_fall_back(&launch, rule, &["build", "."], &empty),
            !cfg!(target_os = "linux")
        );
        assert!(may_fall_back(&launch, rule, &["mount"], &empty));
    }

    #[test]
    fn only_a_pre_receipt_disconnect_can_fall_back() {
        let request = Request::new(
            "vercel".into(),
            vec!["deploy".into()],
            "/project".into(),
            &Environment::new(),
            &Environment::new(),
        );
        let started = || Reply::Started {
            shown_call: Some("vercel deploy".into()),
            notices: vec![],
        };
        for (replies, expected) in [
            (vec![], Outcome::Unavailable),
            (vec![Reply::Received], Outcome::Exit(126)),
            (vec![Reply::Received, started()], Outcome::Exit(126)),
            (vec![Reply::Received, Reply::RunInside], Outcome::Inside),
            (
                vec![Reply::Received, started(), Reply::RunInside],
                Outcome::Exit(126),
            ),
            (
                vec![
                    Reply::Received,
                    started(),
                    Reply::Ended {
                        result: End::Exit { code: 43 },
                    },
                ],
                Outcome::Exit(43),
            ),
            (
                vec![
                    Reply::Received,
                    started(),
                    Reply::Ended {
                        result: End::Signal {
                            signal: libc::SIGINT,
                        },
                    },
                ],
                Outcome::Signal(libc::SIGINT),
            ),
        ] {
            let (client, mut server) = UnixStream::pair().unwrap();
            for reply in replies {
                server
                    .write_all(&super::super::wire::reply_frame(&reply).unwrap())
                    .unwrap();
            }
            drop(server);
            assert_eq!(follow_replies(&client, &request), expected);
        }
    }
}
