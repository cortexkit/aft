use super::*;
use aft::bash_background::closed_login::can_ask_scope;
use aft::sandbox_spawn::with_worker_jail;
use std::collections::HashMap;
use std::os::unix::{fs::symlink, net::UnixListener};

fn seed(home: &Path, relative: &str) -> PathBuf {
    let path = home.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "closing-fixture").unwrap();
    path
}

#[test]
fn native_program_closing_protects_services_and_logins_for_shells_that_can_ask() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let home = f._root.path().join("home");
    let real = f._root.path().join("d.sock");
    let other = f._root.path().join("c.sock");
    let _docker = UnixListener::bind(&real).unwrap();
    let _container = UnixListener::bind(&other).unwrap();
    let alias = home.join(".docker/run/docker.sock");
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    symlink(&real, &alias).unwrap();
    let dynamic = f._root.path().join("alias.sock");
    symlink(&other, &dynamic).unwrap();
    let moved = seed(&home, "moved/credentials.json");
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.worker = SandboxMode::Standard;
        cfg.bash
            .env
            .insert("HOME".into(), home.display().to_string());
        cfg.bash.env.insert(
            "PULUMI_HOME".into(),
            moved.parent().unwrap().display().to_string(),
        );
    });
    let login = seed(&home, ".databrickscfg");
    let key = seed(&home, ".lima/_config/user");
    let orb = seed(&home, ".orbstack/ssh/user");
    let colima = seed(&home, ".colima/default/ssh_config");
    let linked_key = seed(&home, "key-target");
    fs::remove_file(&colima).unwrap();
    symlink(&linked_key, &colima).unwrap();
    let mixed = seed(&home, ".m2/settings.xml");
    let daemon = seed(&home, ".docker/daemon.json");
    let env = HashMap::from([
        ("DOCKER_HOST".into(), format!("unix://{}", alias.display())),
        (
            "CONTAINER_HOST".into(),
            format!("unix://{}", dynamic.display()),
        ),
    ]);

    let support = launcher_support(&f);
    if std::env::var("AFT_TEST_REQUIRE_BWRAP").as_deref() == Ok("1") {
        assert_eq!(support, "bwrap");
    }
    for (worker, offered, door) in [
        (false, false, false),
        (false, false, true),
        (false, true, false),
        (true, true, false),
    ] {
        let closed = offered || door;
        let socket_closed = closed || support == "landlock";
        let mut script = String::new();
        for (path, name, should_read) in [
            (&login, "login", !closed),
            (&moved, "moved", !closed),
            (&key, "lima", !closed),
            (&orb, "orbstack", !closed),
            (&colima, "colima", !closed),
            (&linked_key, "linked-key", !closed),
            (&mixed, "maven", true),
            (&daemon, "daemon", true),
        ] {
            script.push_str(&format!(
                "if /usr/bin/grep -q closing-fixture {} 2>/dev/null; then echo '{name}=read'; else echo '{name}=closed'; fi\n",
                shell_path(path),
            ));
            script.push_str(&format!(
                "# expected {name}={}\n",
                if should_read { "read" } else { "closed" }
            ));
        }
        for (path, name) in [
            (&alias, "docker-alias"),
            (&real, "docker-target"),
            (&dynamic, "container-alias"),
            (&other, "container-target"),
        ] {
            script.push_str(&format!(
                "if /usr/bin/python3 -I -B -c 'import socket, sys; socket.socket(socket.AF_UNIX).connect(sys.argv[1])' {} 2>/dev/null; then echo '{name}=connected'; else echo '{name}=blocked'; fi\n",
                shell_path(path),
            ));
        }
        let handler: Option<Decision> = door.then(|| Arc::new(|_, _| unreachable!()) as Decision);
        let id = with_worker_jail(worker, || {
            let _scope = can_ask_scope(offered);
            f.launch_with_env(&script, handler, env.clone()).0
        });
        let out = f.finish(&id);
        for expected in script
            .lines()
            .filter_map(|line| line.strip_prefix("# expected "))
        {
            assert!(
                out.lines().any(|line| line == expected),
                "{support}/{worker}/{offered}/{door}: missing {expected}: {out}"
            );
        }
        let result = if socket_closed {
            "blocked"
        } else {
            "connected"
        };
        for name in [
            "docker-alias",
            "docker-target",
            "container-alias",
            "container-target",
        ] {
            let expected = format!("{name}={result}");
            assert!(
                out.lines().any(|line| line == expected),
                "{support}/{worker}/{offered}/{door}: missing {expected}: {out}"
            );
        }
    }
}

fn launcher_support(f: &Fixture) -> String {
    let output = Command::new(&f.binary)
        .args(["sandbox-launch", "--support"])
        .output()
        .unwrap();
    let support: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(support["supported"], true, "{support}");
    support["backend"].as_str().unwrap().to_owned()
}
