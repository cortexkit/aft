use super::*;
use aft::bash_background::closed_login::can_ask_scope;
use aft::sandbox_spawn::with_worker_jail;
use std::collections::HashMap;
use std::os::unix::net::UnixListener;

const LOGIN_P4: &str = "The login of `vercel` is closed to commands in the sandbox. Start `vercel` by its name, without a path: the person is asked, and only it runs outside.";
const LOGIN_FALLBACK: &str = "AFT's sandbox keeps the person's saved logins closed to this shell, so `vercel` finds none, even if they are logged in. If you need that login, run the command again with escape_sandbox.";
const SOCKET_P4: &str = "Docker is closed to commands in the sandbox. Start `docker` by its name, without a path: the person is asked, and only it runs outside. If another program talks to Docker itself, ask for the whole command with `escape_sandbox`.";
const SOCKET_M6: &str =
    "Docker is closed to commands in the sandbox. Ask for the whole command with `escape_sandbox`.";

fn unexpected_question() -> Decision {
    Arc::new(|_, _| panic!("the stand-in should run inside, without asking"))
}

fn completed(f: &Fixture, id: &str) -> bash_background::registry::BgTaskSnapshot {
    f.wait_finished_snapshot(id, SESSION, Duration::from_secs(10))
}

fn hint(f: &Fixture, id: &str) -> Option<String> {
    completed(f, id).missed_login.map(|hint| hint.notice())
}

fn login_fixture(f: &Fixture) -> PathBuf {
    let home = f._root.path().join("home");
    let login = home.join(".local/share/com.vercel.cli/auth.json");
    fs::create_dir_all(login.parent().unwrap()).unwrap();
    fs::write(&login, "saved-login").unwrap();
    f.ctx.update_config(|cfg| {
        cfg.bash
            .env
            .insert("HOME".into(), home.display().to_string());
        cfg.sandbox.profile.worker = SandboxMode::Standard;
    });
    login
}

#[test]
fn native_program_hints_login_absolute_path_and_route_fallbacks() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let login = login_fixture(&f);
    f.executable("vercel", &format!("/bin/cat {}", shell_path(&login)));
    let absolute = format!("{} deploy", shell_path(&f.path.join("vercel")));

    for (worker, offered, door, expected) in [
        (false, true, true, Some(LOGIN_P4)),
        (false, true, false, Some(LOGIN_FALLBACK)),
        (true, true, false, Some(LOGIN_FALLBACK)),
        (false, false, false, None),
    ] {
        let id = with_worker_jail(worker, || {
            let _scope = can_ask_scope(offered);
            f.launch(&absolute, door.then(unexpected_question)).0
        });
        let result = completed(&f, &id);
        assert_eq!(
            result.exit_code == Some(0),
            !offered,
            "{}",
            result.output_preview
        );
        assert_eq!(
            result.missed_login.map(|hint| hint.notice()).as_deref(),
            expected,
            "{}",
            result.output_preview
        );
    }

    let _scope = can_ask_scope(true);
    let (id, _) = f.launch(&absolute, Some(unexpected_question()));
    assert_eq!(hint(&f, &id).as_deref(), Some(LOGIN_P4));
    {
        use bash_background::persistence::{resolve_task_layout, session_tasks_dir};
        let task = resolve_task_layout(&session_tasks_dir(&f.storage, SESSION), &id).unwrap();
        let saved = fs::read_to_string(&task.paths.json).unwrap();
        assert!(saved.contains("floor_program"), "{saved}");
        assert!(
            !saved.contains(".azure"),
            "the list of closed places must not stay in the record: {saved}"
        );
    }
    let elsewhere = f.project.join("vercel");
    fs::rename(f.path.join("vercel"), &elsewhere).unwrap();
    let command = format!("{} deploy", shell_path(&elsewhere));
    let (id, _) = f.launch(&command, Some(unexpected_question()));
    assert_eq!(hint(&f, &id).as_deref(), Some(LOGIN_FALLBACK));

    fs::rename(elsewhere, f.path.join("vercel")).unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox
            .programs
            .insert("vercel".into(), SandboxProgramPolicy::Inside);
    });
    let (id, _) = f.launch(&absolute, Some(unexpected_question()));
    assert_eq!(hint(&f, &id).as_deref(), Some(LOGIN_FALLBACK));
}

#[test]
fn native_program_hints_follow_the_scripts_inside_decision() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let login = login_fixture(&f);
    f.executable("vercel", &format!("/bin/cat {}", shell_path(&login)));
    let _scope = can_ask_scope(true);
    let (handler, cards, arrivals) = door_decision::queued_decision(&f, &HashMap::new());
    let (id, _) = f.launch(
        "export VERCEL_TOKEN=from-script; vercel deploy",
        Some(handler),
    );
    assert_eq!(hint(&f, &id).as_deref(), Some(LOGIN_FALLBACK));
    assert!(arrivals.try_recv().is_ok(), "the shim must reach the door");
    assert!(
        cards.try_recv().is_err(),
        "the carrying name keeps this call inside"
    );
}

#[test]
fn native_program_hints_terminal_uses_the_login_fallback() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let login = login_fixture(&f);
    f.executable("vercel", &format!("/bin/cat {}", shell_path(&login)));
    let _scope = can_ask_scope(true);
    let result = f.spawn_with_stdio(
        SESSION,
        &format!("{} deploy", shell_path(&f.path.join("vercel"))),
        Some(unexpected_question()),
        HashMap::new(),
        Duration::from_secs(8),
        true,
    );
    assert!(result.success, "{result:?}");
    let id = result.data["task_id"].as_str().unwrap();
    assert_eq!(hint(&f, id).as_deref(), Some(LOGIN_FALLBACK));
}

#[test]
fn native_program_hints_only_on_failed_socket_diagnostics() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let _login = login_fixture(&f);
    let socket = f._root.path().join("protected.sock");
    let _service = UnixListener::bind(&socket).unwrap();
    f.executable("docker", &format!(
        "/usr/bin/python3 -I -B -c 'import socket, sys\ns = socket.socket(socket.AF_UNIX)\ntry: s.connect(sys.argv[1])\nexcept OSError: sys.exit(\"Cannot connect to the Docker daemon at unix://\" + sys.argv[1] + \". Is the docker daemon running?\")' {}",
        shell_path(&socket),
    ));
    let absolute = format!("{} ps", shell_path(&f.path.join("docker")));
    let env = HashMap::from([("DOCKER_HOST".into(), format!("unix://{}", socket.display()))]);
    for (offered, door, command, expected) in [
        (true, true, absolute.clone(), Some(SOCKET_P4)),
        (true, false, absolute.clone(), Some(SOCKET_M6)),
        (false, false, absolute.clone(), None),
        (true, true, format!("{absolute} || :"), None),
        (true, true, "echo unrelated error >&2; exit 1".into(), None),
    ] {
        let _scope = can_ask_scope(offered);
        let (id, _) = f.launch_with_env(&command, door.then(unexpected_question), env.clone());
        let result = completed(&f, &id);
        assert_eq!(
            result.missed_login.map(|hint| hint.notice()).as_deref(),
            expected,
            "{}",
            result.output_preview
        );
        if expected.is_some() {
            assert_ne!(result.exit_code, Some(0), "{}", result.output_preview);
            assert!(
                result
                    .output_preview
                    .contains("Cannot connect to the Docker daemon"),
                "{}",
                result.output_preview
            );
        }
    }
}

#[test]
fn native_program_hints_recognize_the_vercel_diagnostic_not_a_path_prefix() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let login = login_fixture(&f);
    let _scope = can_ask_scope(true);
    for (body, expected) in [
        ("echo 'Error: No existing credentials found. Please run `vercel login` or pass \"--token\"' >&2; exit 1".into(), Some(LOGIN_P4)),
        (format!("/bin/cat {}.bak", shell_path(&login)), None),
    ] {
        f.executable("vercel", &body);
        let (id, _) = f.launch(&format!("{} deploy", shell_path(&f.path.join("vercel"))), Some(unexpected_question()));
        assert_eq!(hint(&f, &id).as_deref(), expected);
    }
}
