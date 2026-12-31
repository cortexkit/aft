use super::*;
use aft::config::SandboxEscape;
use aft::local_secret::program_door::decision::{Card, CardAnswer, NegativeAnswer};
use aft::local_secret::program_door::queue;
use aft::local_secret::sudo_approval::test_support::{self, FakeSudo};
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "sudo_restart_preview.rs"]
mod sudo_restart_preview;

const RECORDED: &str = include_str!("../../../aft-shell/tests/fixtures/sudo-listings/macos-26.txt");
const PASSWORD: &str = "invented-sudo-door-test-password";
const INPUT_SESSION: &str = "sudo-password-head";
static REQUESTED: AtomicUsize = AtomicUsize::new(0);
type HeldAnswer = (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);
static HELD_ANSWER: Mutex<Option<HeldAnswer>> = Mutex::new(None);

fn install_stand_in(
    f: &Fixture,
    session: &str,
    plain_proof: bool,
) -> (tokio::sync::watch::Sender<bool>, test_support::Installed) {
    let exact = RECORDED
        .split_once("### case no_password\n")
        .unwrap()
        .1
        .split_once("--- $ sudo -k -n -ll /usr/bin/id -u\n")
        .unwrap()
        .1
        .split_once("--- stderr\n")
        .unwrap()
        .0;
    let plain = RECORDED
        .split_once(if plain_proof {
            "### case all_no_password\n"
        } else {
            "### case no_password\n"
        })
        .unwrap()
        .1
        .split_once("--- $ sudo -k -n -l\n")
        .unwrap()
        .1
        .split_once("--- stderr\n")
        .unwrap()
        .0;
    let exact_path = f.project.join("exact-listing");
    let plain_path = f.project.join("plain-listing");
    fs::write(&exact_path, exact).unwrap();
    fs::write(&plain_path, plain).unwrap();
    f.executable(
        "sudo-stand-in",
        &format!(
            r#"
        if [ "$1" = -k ] && [ "$2" = -n ]; then
            case "$3" in
                -ll) [ "$LC_ALL" = C ] && /bin/cat {} ; exit $? ;;
                -l) [ "$LC_ALL" = C ] && /bin/cat {} ; exit $? ;;
            esac
            printf '%s|%s|%s\n' "$3" "$PATH" "${{SUDO_PROBE_TEST-unset}}" >> {}
            exit 1
        fi
        exit 97
    "#,
            shell_path(&exact_path),
            shell_path(&plain_path),
            shell_path(&f.project.join("starts"))
        ),
    );
    let (fake, keep) = FakeSudo::without_approval_sources(f.path.join("sudo-stand-in"));
    (keep, test_support::install(session, fake))
}

fn decision(f: &Fixture, level: SandboxMode, ask: queue::Ask) -> Decision {
    decision_with_options(
        f,
        level,
        ask,
        queue::SudoOptions::for_call(false, None, None),
    )
}

fn decision_with_options(
    f: &Fixture,
    level: SandboxMode,
    ask: queue::Ask,
    options: queue::SudoOptions,
) -> Decision {
    f.ctx
        .update_config(|config| config.sandbox.profile.head = level);
    queue::decision_with_sudo(
        f.ctx.bash_background(),
        queue::Inputs {
            environment: door::EnvironmentSources::from_settings(
                "/usr/bin:/bin".as_ref(),
                &Default::default(),
                Default::default(),
            ),
            policies: Default::default(),
            home: f.project.clone(),
            closed_to_escapes: vec![],
            sandbox_closes: Arc::new(|_| false),
            grants: None,
            escape: SandboxEscape::Allow,
            shell: "/bin/bash".into(),
            level,
            background: true,
            description: Some("Install updates".into()),
            test_supervisor: Some(f.binary.clone()),
        },
        ask,
        options,
    )
}

fn launch(f: &Fixture, session: &str, script: &str, handler: Decision) -> String {
    let response = f.spawn_for_session(session, script, Some(handler), Default::default());
    assert!(response.success, "{response:?}");
    f.finish_for_session(response.data["task_id"].as_str().unwrap(), session)
}

#[test]
fn native_program_door_sudo_asks_for_each_sandboxed_start_even_under_allow() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let session = "sudo-ask-head";
    let other_session = "sudo-ask-next-head";
    let _stand_in = install_stand_in(&f, session, false);
    let _other = install_stand_in(&f, other_session, false);
    let cards = Arc::new(Mutex::new(Vec::<Card>::new()));
    let handler = decision(
        &f,
        SandboxMode::Strict,
        Arc::new({
            let cards = cards.clone();
            move |card, mut slot| {
                assert!(slot.filed());
                cards.lock().unwrap().push(card);
                Box::pin(async move {
                    slot.settled();
                    CardAnswer::SudoConsent
                })
            }
        }),
    );
    let script_path = f.project.join("script");
    fs::write(&script_path, "sudo /bin/echo from-script\n").unwrap();
    let output = launch(
        &f,
        session,
        &format!(
            r#"
        sudo /bin/echo first; echo first:$?
        /bin/bash {}
        call() {{ sudo /bin/echo from-function; }}; call
        sudo /bin/echo left | sudo /bin/echo right
        (sudo /bin/echo from-subshell)
        sudo /bin/echo background & wait $!
        true
    "#,
            shell_path(&script_path)
        ),
        handler.clone(),
    );
    let second = launch(
        &f,
        other_session,
        "sudo /bin/echo first; echo next:$?",
        handler,
    );
    assert!(output.contains("first:1"), "{output}");
    assert!(second.contains("next:1"), "{second}");
    let cards = cards.lock().unwrap();
    assert_eq!(cards.len(), 8);
    assert!(cards
        .iter()
        .all(|card| card.always.is_none() && card.sudo_fingerprint == Some(false)));
    let starts = fs::read_to_string(f.project.join("starts")).unwrap();
    assert_eq!(
        starts.lines().count(),
        8,
        "the status-1 command must not be retried"
    );
    assert!(
        starts
            .lines()
            .all(|line| line == "/bin/echo|/usr/bin:/bin|unset"),
        "{starts}"
    );
}

#[test]
fn native_program_door_sudo_open_uses_the_call_environment_and_never_asks_when_proven() {
    let f = Fixture::new();
    let session = "sudo-open-head";
    let _stand_in = install_stand_in(&f, session, true);
    let handler = decision(
        &f,
        SandboxMode::Off,
        Arc::new(|_, _| panic!("Open NOPASSWD must not ask")),
    );
    let output = launch(&f, session, "export SUDO_PROBE_TEST=local; sudo -i; echo login:$?; sudo /bin/echo direct; echo direct:$?", handler.clone());
    assert!(
        output.contains("login:1") && output.contains("direct:1"),
        "{output}"
    );
    let starts = fs::read_to_string(f.project.join("starts")).unwrap();
    assert_eq!(starts.lines().count(), 2);
    assert!(
        starts
            .lines()
            .all(|line| line.ends_with("|local") && line.contains(f.path.to_str().unwrap())),
        "{starts}"
    );
    f.executable("sudo", "exit 97");
    let script = format!(
        "env -i {} /bin/echo refused",
        shell_path(&f.path.join("sudo"))
    );
    let refused = f.spawn_for_session(session, &script, Some(handler.clone()), Default::default());
    assert!(!refused.success, "{refused:?}");
    assert!(format!("{refused:?}").contains("Start `sudo` by its name, without a path"));
    launch(
        &f,
        session,
        &format!("/bin/ls -l {}", shell_path(&f.path.join("sudo"))),
        handler,
    );
}

#[test]
fn native_program_door_sudo_remembers_declines_and_refuses_bad_shape_before_a_card() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let session = "sudo-refused-head";
    let _stand_in = install_stand_in(&f, session, false);
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler = decision(
        &f,
        SandboxMode::Strict,
        Arc::new({
            let seen = seen.clone();
            move |card, _| {
                assert_eq!(card.command, "sudo /bin/echo declined");
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { CardAnswer::Negative(NegativeAnswer::Declined) })
            }
        }),
    );
    let output = launch(&f, session, "sudo -E /bin/echo rejected; echo shape:$?; sudo /bin/echo declined; sudo /bin/echo declined; echo declined:$?", handler);
    assert!(
        output.contains("shape:126") && output.contains("declined:126"),
        "{output}"
    );
    assert_eq!(
        output
            .matches("The person declined to run `sudo /bin/echo declined`. It didn't start.")
            .count(),
        2,
        "{output}"
    );
    assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(!f.project.join("starts").exists());
}

pub(super) fn password_provider() {
    use aft::local_secret::approval::{Approved, Provider};
    use aft::local_secret::refusal::{Program, Refusal};
    use aft::secret::vault;
    fn now_ms() -> i64 {
        vault::now_ms().min(i64::MAX as u64) as i64
    }
    aft::local_secret::approval::install_provider(Provider {
        consent: |_| Err(Refusal::SecretApprovalUnavailable),
        sudo: |broker, request| {
            Box::pin(async move {
                let display = request.door_display.unwrap();
                assert!(display.command.starts_with("sudo "));
                assert_eq!(display.description.as_deref(), Some("Install updates"));
                assert_eq!(request.expects, "Not specified.");
                assert_eq!(broker.context.purpose, "Install updates");
                assert_eq!(
                    broker.context.argv[..4],
                    ["/usr/bin/sudo", "-S", "-k", "--"]
                );
                if broker.context.session == INPUT_SESSION {
                    REQUESTED.fetch_add(1, Ordering::Relaxed);
                }
                if display.command.ends_with("vanished") {
                    let (filed, yes) = HELD_ANSWER.lock().unwrap().take().unwrap();
                    filed.send(()).unwrap();
                    yes.await.unwrap();
                }
                sudo_restart_preview::observe_password_request(&display.command).await;
                Ok(Approved::new(
                    vault::Material::new(PASSWORD.as_bytes().to_vec()),
                    Some(now_ms() + 60_000),
                    broker.context.stamp,
                    broker.authorization,
                    Program::Sudo,
                    None,
                    broker.lost,
                    now_ms,
                ))
            })
        },
        program_input: |broker, request| {
            Box::pin(aft_subc::testing::approve_program_input(broker, request))
        },
        ssh_sign: |_, _| unreachable!(),
        git: |_, _| unreachable!(),
    });
}

fn password_door(
    f: &Fixture,
    session: &str,
    level: SandboxMode,
) -> (
    Decision,
    test_support::Installed,
    tokio::sync::watch::Sender<bool>,
) {
    password_provider();
    fs::create_dir(f.path.join("pam.d")).unwrap();
    fs::write(f.path.join("pam.d/sudo"), "auth required pam_permit.so\n").unwrap();
    f.executable(
        "sudo-password",
        &format!(
            r#"
        if [ "$1" = -k ] && [ "$2" = -n ]; then
            printf 'sudo: a password is required\n' >&2
            exit 1
        fi
        [ "$1" = -S ] && [ "$2" = -k ] || exit 99
        shift 3
        case "$2" in
            *no-prompt*) ;;
            *) printf '%s' "$SUDO_PROMPT" >&2
                IFS= read -r password || exit 95
                [ "$password" = {PASSWORD} ] || exit 96 ;;
        esac
        case "$2" in
            *mask-output*)
                printf 'out\000<%s>|<%s' "$password" "${{password%door-test-password}}"
                printf 'err\377<%s>|<%s' "$password" "${{password%door-test-password}}" >&2
                /bin/sleep .15
                printf '%s>\000end' "${{password#invented-sudo-}}"
                printf '%s>\377end' "${{password#invented-sudo-}}" >&2
                exit 0 ;;
            *late-output*)
                (
                    attempts=0
                    while [ ! -e late-release ] && [ "$attempts" -lt 250 ]; do
                        /bin/sleep .02
                        attempts=$((attempts + 1))
                    done
                    [ -e late-release ] || exit 1
                    printf 'late-out<%s>\n' "$password"
                    printf 'late-err<%s>\n' "$password" >&2
                ) &
                exit 0 ;;
            *binary-output*|*burst-pid*) exec "$@" ;;
            *no-prompt-timeout*|*password-timeout*)
                /bin/bash -c 'IFS= read -r extra; printf "input or EOF reached an unverified reader\n"' ;;
            *no-prompt-disconnect*)
                "$@"; /bin/sleep 20 ;;
            *late-input*) : > "$2.ready"; exec "$@" ;;
            *no-prompt-tee*|*large-input*) exec "$@" ;;
            *delayed-login*)
                # The bash of macOS gives the same status for a timeout and the end of input.
                /bin/bash -c 'SECONDS=0; ! IFS= read -r -t 3 extra && [ "$SECONDS" -ge 2 ]' || exit 89
                exec "$@" ;;
            *interpreter*) exec /bin/bash "$@" ;;
            *pam-retry*)
                /bin/bash -c 'if IFS= read -r -t 1 extra; then printf "%s" "$extra" > "$1"; fi' retry "$2"
                printf '%s' "$SUDO_PROMPT" >&2
                if IFS= read -r extra; then printf '%s' "$extra" > "$2"; fi
                exit 90 ;;
            *wrong-password*)
                printf '%s' "$SUDO_PROMPT" >&2
                if IFS= read -r extra; then printf '%s' "$extra" > "$2"; fi
                exit 90 ;;
            *silent-empty*) /bin/sleep 15; exit 47 ;;
            *early-exit*) exit 61 ;;
            loop-*|close-input|signal-input|-n1) exec "$@" ;;
        esac
        if IFS= read -r extra; then exit 97; fi
        printf 'received only the password\n' >> {}
        printf 'child stdout\n'
        printf 'child stderr\n' >&2
        exit 43
    "#,
            shell_path(&f.project.join("starts"))
        ),
    );
    if cfg!(target_os = "macos") {
        // macOS names a script's process after its shell. The real sudo never
        // looks like the `/bin/sh` scripts that it starts here, so neither may
        // this one.
        let path = f.path.join("sudo-password");
        let script = fs::read_to_string(&path).unwrap();
        fs::write(&path, script.replacen("#!/bin/sh", "#!/bin/dash", 1)).unwrap();
    }
    let (fake, keep) = FakeSudo::without_approval_sources(f.path.join("sudo-password"));
    let installed = test_support::install(session, fake);
    let db = Arc::new(aft::db::DbMutex::new(
        aft::db::open(&f.storage.join("password-card.db")).unwrap(),
    ));
    let options = queue::SudoOptions::for_call(true, Some(f.project.clone()), Some(db));
    let handler = decision_with_options(
        f,
        level,
        Arc::new(|_, _| panic!("a password request must not file ordinary consent")),
        options,
    );
    (handler, installed, keep)
}

#[test]
fn native_program_door_sudo_password_guards_piped_input_and_handles_disconnects() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let session = INPUT_SESSION;
    f.executable("read-under-bash", "exit 98");
    fs::write(
        f.path.join("read-under-bash"),
        "#!/bin/bash\nIFS= read -r line && printf '%s\\n' \"$line\" > \"$1\"\n",
    )
    .unwrap();
    f.executable(
        "read-one",
        "IFS= read -r line && printf 'read-one:%s\\n' \"$line\"",
    );
    f.executable(
        "close-input",
        "exec 0<&-; /bin/sleep .4; printf 'survived closed stdin\\n'",
    );
    f.executable("signal-input", "exec 0<&-; /bin/sleep .3; kill -TERM $$");
    let (handler, _installed, _keep) = password_door(&f, session, SandboxMode::Strict);
    let output = launch(
        &f,
        session,
        r#"
        sudo /bin/echo foreground </dev/null; echo foreground:$?
        sudo /bin/echo background </dev/null & wait $!; echo background:$?
        printf '' | sudo /bin/echo pipe-eof; echo pipe-eof:$?
    "#,
        handler.clone(),
    );
    for text in ["foreground:43", "background:43", "pipe-eof:43"] {
        assert!(output.contains(text), "{output}");
    }
    assert_eq!(REQUESTED.load(Ordering::Relaxed), 3);
    assert_eq!(output.matches("child stdout").count(), 3, "{output}");
    assert_eq!(output.matches("child stderr").count(), 3, "{output}");
    assert!(!output.contains(PASSWORD));
    assert_eq!(
        fs::read_to_string(f.project.join("starts"))
            .unwrap()
            .lines()
            .count(),
        3
    );

    let (filed, waiting) = std::sync::mpsc::channel();
    let (yes, held) = tokio::sync::oneshot::channel();
    *HELD_ANSWER.lock().unwrap() = Some((filed, held));
    let pid_path = f.project.join("waiting-shim-pid");
    let task = f.spawn_for_session(
        session,
        &format!(
            "sudo /bin/echo vanished </dev/null & shim=$!; echo $shim > {}; wait $shim; true",
            shell_path(&pid_path),
        ),
        Some(handler.clone()),
        Default::default(),
    );
    assert!(task.success, "{task:?}");
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let pid: libc::pid_t = fs::read_to_string(pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 1);
    // This is the shim launched and still waited on by the test shell.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    f.finish_for_session(task.data["task_id"].as_str().unwrap(), session);
    assert!(
        yes.send(()).is_err(),
        "the ended start was still waiting for a yes"
    );
    assert_eq!(
        fs::read_to_string(f.project.join("starts"))
            .unwrap()
            .lines()
            .count(),
        3
    );

    check_input_relay(&f, session, handler.clone());
    check_unread_input(&f, session, handler.clone());
    check_sudo_disconnect(&f, session, handler, &HELD_ANSWER);
}

#[test]
fn native_program_door_sudo_password_masks_output_and_preserves_pipe_lifetime() {
    skip_if_landlock_absent!();
    // The first task of this chat starts without any existing output mask.
    let f = Fixture::new();
    let session = "sudo-forwarding-head";
    let (handler, _installed, _keep) = password_door(&f, session, SandboxMode::Strict);
    check_sudo_output(&f, session, handler.clone(), PASSWORD);
    check_sudo_output_pipes(&f, session, handler);
}

fn assert_masked_file(f: &Fixture, name: &str, password: &str, expected: &[u8]) {
    let bytes = fs::read(f.project.join(name)).unwrap();
    assert!(!bytes
        .windows(password.len())
        .any(|part| part == password.as_bytes()));
    let prefix = b"{{ck-secret:local-";
    let mut normalized = Vec::new();
    let mut rest = bytes.as_slice();
    // The shim writes its own environment notices before sudo starts.
    if name.ends_with("-err") {
        while rest.starts_with(b"aft: ") {
            let newline = rest.iter().position(|&byte| byte == b'\n').unwrap();
            rest = &rest[newline + 1..];
        }
    }
    while let Some(i) = rest.windows(prefix.len()).position(|part| part == prefix) {
        normalized.extend_from_slice(&rest[..i]);
        let label = i + prefix.len();
        assert!(rest[label..label + 32].iter().all(u8::is_ascii_hexdigit));
        assert_eq!(&rest[label + 32..label + 34], b"}}");
        normalized.extend_from_slice(b"MASK");
        rest = &rest[label + 34..];
    }
    normalized.extend_from_slice(rest);
    assert_eq!(normalized, expected, "{name}");
}

fn check_sudo_output(f: &Fixture, session: &str, handler: Decision, password: &str) {
    launch(
        f,
        session,
        "sudo /bin/echo mask-output </dev/null >masked-out 2>masked-err",
        handler.clone(),
    );
    assert_masked_file(f, "masked-out", password, b"out\0<MASK>|<MASK>\0end");
    assert_masked_file(f, "masked-err", password, b"err\xff<MASK>|<MASK>\xffend");

    let payload: Vec<u8> = (0..=255).cycle().take(20 * 1024 * 1024).collect();
    fs::write(f.project.join("binary-output"), &payload).unwrap();
    let response = f.spawn_with_limit(
        session,
        "{ sudo /bin/cat binary-output </dev/null || exit; printf 'script-next\\n'; } >binary-saved",
        Some(handler.clone()),
        Default::default(),
        Duration::from_secs(30),
    );
    assert!(response.success, "{response:?}");
    f.finish_with_limit(
        response.data["task_id"].as_str().unwrap(),
        session,
        Duration::from_secs(32),
    );
    let saved = fs::read(f.project.join("binary-saved")).unwrap();
    let (binary, next) = saved.split_at(payload.len());
    assert_eq!(blake3::hash(binary), blake3::hash(&payload));
    assert_eq!(next, b"script-next\n");

    let started = Instant::now();
    launch(
        f,
        session,
        "{ sudo /bin/echo late-output </dev/null 2>late-err || exit; printf 'script-next\\n'; : > late-release; } >>late-out",
        handler,
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "sudo waited for the descendant's pipe to close"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fs::read(f.project.join("late-err")).is_ok_and(|bytes| bytes.ends_with(b">\n"))
        || !fs::read(f.project.join("late-out")).is_ok_and(|bytes| bytes.ends_with(b">\n"))
    {
        assert!(
            Instant::now() < deadline,
            "the descendant's output didn't arrive"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_masked_file(f, "late-out", password, b"script-next\nlate-out<MASK>\n");
    assert_masked_file(f, "late-err", password, b"late-err<MASK>\n");
}

fn check_sudo_output_pipes(f: &Fixture, session: &str, handler: Decision) {
    f.executable(
        "door-burst",
        "echo $$ > \"$1\"; exec /usr/bin/yes door-output",
    );
    let burst = shell_path(&f.path.join("door-burst"));
    let start = Instant::now();
    let output = launch(
        f,
        session,
        &format!("set +o pipefail; sudo {burst} head-burst-pid </dev/null | /usr/bin/head -n 1; echo script-next"),
        handler.clone(),
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "head did not unblock sudo"
    );
    assert!(output.contains("door-output\nscript-next"), "{output}");
    let pid: libc::pid_t = fs::read_to_string(f.project.join("head-burst-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );

    let response = f.spawn_for_session(
        session,
        &format!("sudo {burst} blocked-burst-pid </dev/null | /bin/bash -c 'read -r _; : > blocked-ready; exec /bin/sleep 20'"),
        Some(handler),
        Default::default(),
    );
    assert!(response.success, "{response:?}");
    let id = response.data["task_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f.project.join("blocked-ready").exists() {
        assert!(Instant::now() < deadline, "the pipeline never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Let the endless writer fill the pipe now that its reader has stopped.
    std::thread::sleep(Duration::from_millis(100));
    let stopping = Instant::now();
    f.ctx.bash_background().kill(id, session).unwrap();
    f.wait_finished_snapshot(id, session, Duration::from_secs(4));
    assert!(
        stopping.elapsed() < Duration::from_secs(4),
        "Stop waited on blocked output"
    );
}

fn check_unread_input(f: &Fixture, session: &str, handler: Decision) {
    fs::write(f.path.join("pam.d/sudo"), "auth required pam_permit.so\n").unwrap();
    let task = f.spawn_with_limit(
        session,
        r#"
        printf 'one\ntwo\nthree\n' > list
        while IFS= read -r word; do sudo /bin/echo "loop-file-$word"; done < list
        { sudo bin/read-one loop-read; IFS= read -r second; IFS= read -r third;
          printf 'remaining:%s:%s\n' "$second" "$third"; } < list
        printf 'one\ntwo\nthree\n' | while IFS= read -r word; do sudo /bin/echo "loop-pipe-$word"; done
        (/bin/sleep .2; printf 'first from head\n'; /usr/bin/yes filler) | sudo /usr/bin/head -n1
        echo head-status:${PIPESTATUS[1]}
        /usr/bin/yes filler | sudo bin/close-input close-input
        echo closed-input-status:"${PIPESTATUS[*]}"
        /usr/bin/yes filler | sudo bin/signal-input signal-input
        echo signal-input-status:"${PIPESTATUS[*]}"
        "#,
        Some(handler),
        Default::default(),
        Duration::from_secs(12),
    );
    assert!(task.success, "{task:?}");
    let snapshot = f.finish_snapshot(
        task.data["task_id"].as_str().unwrap(),
        session,
        Duration::from_secs(15),
    );
    let output = snapshot.output_preview;
    let note = snapshot.program_door_result_note.unwrap();
    for line in [
        "loop-file-one",
        "loop-file-two",
        "loop-file-three",
        "read-one:one",
        "remaining:two:three",
        "loop-pipe-one",
        "first from head",
        "head-status:0",
        "survived closed stdin",
        "closed-input-status:141 0",
        "signal-input-status:141 143",
    ] {
        assert!(output.contains(line), "missing {line}: {output}");
    }
    if !output.contains("loop-pipe-two") || !output.contains("loop-pipe-three") {
        assert!(
            note.contains("`sudo` took input that `echo` didn't read"),
            "{note}"
        );
    }
    let warning = "`sudo` took input that `close-input` didn't read, so the rest of this command may be missing it. Give it none: `sudo close-input … < /dev/null`.";
    assert_eq!(note.matches(warning).count(), 1, "{note}");
    assert!(
        !note.contains("`sudo` took input that `signal-input`"),
        "{note}"
    );
    assert!(
        !note.contains("`sudo` took input that `read-one`"),
        "{note}"
    );
    assert!(!note.contains("invented-sudo-door-test-password"), "{note}");
    assert!(!output.contains("`sudo` took input"), "{output}");
}

fn check_input_relay(f: &Fixture, session: &str, handler: Decision) {
    let task = f.spawn_with_limit(
        session,
        r#"
        (printf 'login input\n' | sudo /usr/bin/tee delayed-login >/dev/null; echo delayed:$?) &
        (printf 'unprompted input\n' | sudo /usr/bin/tee no-prompt-tee >/dev/null; echo unprompted:$?) &
        ((while [ ! -f late-input.ready ]; do /bin/sleep .05; done; /bin/sleep 15; printf 'late input\n') |
            sudo /usr/bin/tee late-input >/dev/null; echo late:$?) &
        (printf 'script input\n' | sudo bin/read-under-bash interpreter; echo script:$?) &
        (/usr/bin/head -c 20000000 /dev/zero | sudo /usr/bin/tee large-input >/dev/null; echo large:$?) &
        (printf 'withheld\n' | sudo /bin/echo wrong-password; echo retry:$?) &
        (printf 'withheld\n' | sudo /bin/echo early-exit; echo early:$?) &
        (sudo /bin/echo silent-empty </dev/null; echo empty:$?) &
        (SECONDS=0; printf 'withheld\n' | sudo /bin/echo password-timeout; echo timeout:$?:$SECONDS) &
        (SECONDS=0; printf 'withheld\n' | sudo /bin/echo no-prompt-timeout; echo no-prompt:$?:$SECONDS) &
        wait
    "#,
        Some(handler.clone()),
        Default::default(),
        Duration::from_secs(45),
    );
    assert!(task.success, "{task:?}");
    let output = f.finish_with_limit(
        task.data["task_id"].as_str().unwrap(),
        session,
        Duration::from_secs(48),
    );
    for text in [
        "delayed:0",
        "unprompted:0",
        "late:0",
        "script:0",
        "large:0",
        "retry:126",
        "early:61",
        "empty:47",
    ] {
        assert!(output.contains(text), "missing {text}: {output}");
    }
    for (label, minimum) in [("timeout", 10), ("no-prompt", 30)] {
        let line = output
            .lines()
            .find(|line| line.starts_with(&format!("{label}:126:")))
            .unwrap_or_else(|| panic!("missing {label}: {output}"));
        let elapsed: u32 = line.rsplit(':').next().unwrap().trim().parse().unwrap();
        assert!((minimum..minimum + 5).contains(&elapsed), "{line}");
    }
    assert_eq!(output.matches("aft: AFT couldn't see that `sudo` started `echo`, so it passed on no input and ended it.").count(), 2, "{output}");
    assert!(
        !output.contains("input or EOF reached an unverified reader"),
        "{output}"
    );
    assert!(!f.project.join("wrong-password").exists());
    for (file, expected) in [
        ("delayed-login", "login input\n"),
        ("no-prompt-tee", "unprompted input\n"),
        ("late-input", "late input\n"),
        ("interpreter", "script input\n"),
    ] {
        assert_eq!(fs::read_to_string(f.project.join(file)).unwrap(), expected);
    }

    assert_eq!(
        fs::metadata(f.project.join("large-input")).unwrap().len(),
        20_000_000
    );

    fs::write(f.path.join("pam.d/sudo"), "auth include common-auth\n").unwrap();
    fs::write(
        f.path.join("pam.d/common-auth"),
        "auth optional pam_exec.so /bin/bash\n",
    )
    .unwrap();
    let output = launch(
        f,
        session,
        "printf 'withheld\n' | sudo bin/read-under-bash pam-retry; echo pam-retry:$?",
        handler,
    );
    assert!(output.contains("pam-retry:126"), "{output}");
    assert!(
        output.contains("sudo did not accept the password"),
        "{output}"
    );
    assert!(!f.project.join("pam-retry").exists());
}

fn check_sudo_disconnect(
    f: &Fixture,
    session: &str,
    handler: Decision,
    held_answer: &Mutex<
        Option<(
            std::sync::mpsc::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
) {
    let (transports, transport) = std::sync::mpsc::channel();
    let handler: Decision = Arc::new(move |start, connection| {
        transports
            .send(door::clone_transport_for_test(&connection).unwrap())
            .unwrap();
        handler(start, connection)
    });
    let (filed, waiting) = std::sync::mpsc::channel();
    let (yes, held) = tokio::sync::oneshot::channel();
    *held_answer.lock().unwrap() = Some((filed, held));
    let task = f.spawn_for_session(
        session,
        "sudo /bin/echo vanished </dev/null; echo lost:$?",
        Some(handler.clone()),
        Default::default(),
    );
    assert!(task.success, "{task:?}");
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    transport
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    let output = f.finish_for_session(task.data["task_id"].as_str().unwrap(), session);
    assert!(
        output.contains("aft: AFT restarted while `sudo` waited for the person. It didn't start."),
        "{output}"
    );
    assert!(output.contains("lost:126"), "{output}");
    assert!(yes.send(()).is_err());

    let task = f.spawn_for_session(
        session,
        "printf 'already read\n' | sudo /usr/bin/tee no-prompt-disconnect >/dev/null; echo lost:$?",
        Some(handler),
        Default::default(),
    );
    assert!(task.success, "{task:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let file = f.project.join("no-prompt-disconnect");
    while fs::read_to_string(&file).as_deref().ok() != Some("already read\n") {
        assert!(
            Instant::now() < deadline,
            "the quiet command never read the input"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    transport
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    let output = f.finish_for_session(task.data["task_id"].as_str().unwrap(), session);
    assert!(output.contains("aft: AFT lost contact with `sudo /usr/bin/tee no-prompt-disconnect`. Its result isn't known, and it may still run."), "{output}");
    assert!(output.contains("lost:126"), "{output}");
}
