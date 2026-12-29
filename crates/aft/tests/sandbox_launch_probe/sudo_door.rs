use super::*;
use aft::config::SandboxEscape;
use aft::local_secret::approval::{ApprovalFuture, Consent};
use aft::local_secret::program_door::decision::{Card, CardAnswer, NegativeAnswer};
use aft::local_secret::program_door::queue;
use aft::local_secret::sudo_approval::test_support::{self, FakeSudo};
use aft::local_secret::{cards, sealed_text::SealedText};
use aft_net::secret::vault::SecretUseTransport;
use serde_json::Value;

const RECORDED: &str = include_str!("../../../aft-shell/tests/fixtures/sudo-listings/macos-26.txt");

struct NoPasswordCard;

impl Consent for NoPasswordCard {
    fn request<'a>(&'a self, _: Value, _: Option<&'a SealedText>) -> ApprovalFuture<'a, String> {
        panic!("a no-password invocation must not request a password card")
    }
    fn read<'a>(&'a self, _: &'a str, _: bool) -> ApprovalFuture<'a, Value> {
        panic!("no password card was filed")
    }
    fn withdraw<'a>(
        &'a self,
        _: &'a cards::PendingCard,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = cards::Withdrawal> + Send + 'a>> {
        panic!("no password card was filed")
    }
}

impl SecretUseTransport for NoPasswordCard {
    fn secret_use(&self, _: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        panic!("a no-password invocation must not call the vault")
    }
}

fn install_stand_in(f: &Fixture, session: &str, plain_proof: bool) -> impl Drop {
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
    let (keep, lost) = tokio::sync::watch::channel(false);
    let installed = test_support::install(
        session,
        FakeSudo {
            executable: f.path.join("sudo-stand-in"),
            trusted: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            consent: Arc::new(NoPasswordCard),
            vault: Arc::new(NoPasswordCard),
            lost,
        },
    );
    (keep, installed)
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

#[test]
fn native_program_door_sudo_password_starts_directly_with_empty_input_and_keeps_streams() {
    skip_if_landlock_absent!();
    use aft::local_secret::approval::{Approved, Provider};
    use aft::local_secret::refusal::{Program, Refusal};
    use aft::secret::vault;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const PASSWORD: &str = "invented-sudo-door-test-password";
    static REQUESTED: AtomicUsize = AtomicUsize::new(0);
    fn now_ms() -> i64 {
        vault::now_ms().min(i64::MAX as u64) as i64
    }
    aft::local_secret::approval::install_provider(Provider {
        consent: |_| Err(Refusal::SecretApprovalUnavailable),
        sudo: |broker, request| {
            Box::pin(async move {
                let display = request.door_display.unwrap();
                assert!(display.command.starts_with("sudo /bin/echo "));
                assert_eq!(display.description.as_deref(), Some("Install updates"));
                assert_eq!(request.expects, "Not specified.");
                assert_eq!(broker.context.purpose, "Install updates");
                assert_eq!(
                    broker.context.argv[..4],
                    ["/usr/bin/sudo", "-S", "-k", "--"]
                );
                REQUESTED.fetch_add(1, Ordering::Relaxed);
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
        ssh_sign: |_, _| unreachable!(),
        git: |_, _| unreachable!(),
    });
    let f = Fixture::new();
    let session = "sudo-password-head";
    f.executable(
        "sudo-password",
        &format!(
            r#"
        if [ "$1" = -k ] && [ "$2" = -n ]; then
            printf 'sudo: a password is required\n' >&2
            exit 1
        fi
        [ "$1" = -S ] && [ "$2" = -k ] || exit 99
        printf '%s' "$SUDO_PROMPT" >&2
        IFS= read -r password || exit 95
        [ "$password" = {PASSWORD} ] || exit 96
        if IFS= read -r extra; then exit 97; fi
        printf 'received only the password\n' >> {}
        printf 'child stdout\n'
        printf 'child stderr\n' >&2
        exit 43
    "#,
            shell_path(&f.project.join("starts"))
        ),
    );
    let (_keep, lost) = tokio::sync::watch::channel(false);
    let _installed = test_support::install(
        session,
        FakeSudo {
            executable: f.path.join("sudo-password"),
            trusted: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            consent: Arc::new(NoPasswordCard),
            vault: Arc::new(NoPasswordCard),
            lost,
        },
    );
    let db = Arc::new(aft::db::DbMutex::new(
        aft::db::open(&f.storage.join("password-card.db")).unwrap(),
    ));
    let options = queue::SudoOptions::for_call(true, Some(f.project.clone()), Some(db));
    let handler = decision_with_options(
        &f,
        SandboxMode::Strict,
        Arc::new(|_, _| panic!("a password request must not file ordinary consent")),
        options,
    );
    let output = launch(
        &f,
        session,
        r#"
        sudo /bin/echo foreground </dev/null; echo foreground:$?
        sudo /bin/echo background </dev/null & wait $!; echo background:$?
        printf never | sudo /bin/echo piped; echo piped:$?
    "#,
        handler,
    );
    for text in ["foreground:43", "background:43", "piped:126"] {
        assert!(output.contains(text), "{output}");
    }
    assert_eq!(REQUESTED.load(Ordering::Relaxed), 2);
    assert_eq!(output.matches("child stdout").count(), 2, "{output}");
    assert_eq!(output.matches("child stderr").count(), 2, "{output}");
    assert!(!output.contains(PASSWORD));
    assert_eq!(
        fs::read_to_string(f.project.join("starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}
