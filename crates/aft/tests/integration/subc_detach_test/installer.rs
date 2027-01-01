use super::*;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::{
    fs::{symlink, PermissionsExt},
    process::CommandExt,
};

const VERSION: &str = "1.9.4";
const NPM: &str = r#"#!/bin/sh
set -eu
if test "$1" = --version; then
    echo 10.1.0
    exit 0
fi
test "$1" = install
for arg do target="$arg"; done
test "$target" = '@biomejs/biome@1.9.4'
if test -f "$NPM_FIXTURE/retry"; then
    mkdir -p node_modules/.bin
    printf '#!/bin/sh\nexit 0\n' > node_modules/.bin/biome
    chmod +x node_modules/.bin/biome
    printf '%s\n' "$PPID" > "$NPM_FIXTURE/restarted"
    exit 0
fi

# Leave the entrypoint alone, but simulate a partially rewritten dependency.
echo partial > node_modules/half-written
trap '' TERM
heartbeat() {
    attempts=0
    while test "$attempts" -lt 1500; do
        printf '.\n' >> "$NPM_FIXTURE/$1"
        attempts=$((attempts + 1))
        sleep 0.02
    done
}
heartbeat descendant &
heartbeat npm
"#;

#[test]
fn subc_installer_processes_stop_on_goodbye() {
    stops_installer(false);
}

#[test]
fn subc_installer_processes_stop_on_sigterm() {
    stops_installer(true);
}

fn stops_installer(sigterm: bool) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check_installer_exit(sigterm));
}

async fn check_installer_exit(sigterm: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project = root.join("project");
    let config = root.join("config/cortexkit");
    let home = root.join("home");
    let cache = root.join("cache");
    let package = cache.join("lsp-packages/%40biomejs%2Fbiome");
    let binary = package.join("node_modules/.bin/biome");
    let conn_dir = root.join("connection");
    let fixture = root.join("fake-npm");
    let bin = fixture.join("bin");
    let npm = fixture.join("node_modules/npm");
    for dir in [
        project.as_path(),
        &config,
        &home,
        &conn_dir,
        &bin,
        &npm,
        binary.parent().unwrap(),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(project.join("biome.json"), "{}\n").unwrap();
    fs::write(
        config.join("aft.jsonc"),
        json!({
            "storage_dir": root.join("storage"),
            "indexes": {"trigram": false, "semantic": false, "callgraph": false},
            "lsp": {"auto_install": true, "versions": {"@biomejs/biome": VERSION}},
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        npm.join("package.json"),
        r#"{"name":"npm","version":"10.1.0","bin":"npm-cli.js"}"#,
    )
    .unwrap();
    let cli = npm.join("npm-cli.js");
    // npm identity validation follows symlinks, so the real executable must
    // be inside the fixture's npm package alongside its manifest.
    crate::test_helpers::executable_cache::write_executable(&cli, NPM.as_bytes()).unwrap();
    symlink(&cli, bin.join("npm")).unwrap();
    fs::write(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    crate::test_helpers::lsp_cache::record_npm_install(&package, &binary, "1.8.3");

    let listener = write_connection_file(&conn_dir).await;
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let stderr = root.join("module.stderr");
    let spawn = || {
        ModuleProcess::spawn_with_exit_hooks(
            &conn_dir.join("subc-connection.json"),
            &root.join("config"),
            &root.join("data"),
            Some(&stderr),
            Some(&bin),
            false,
            false,
            "40",
            None,
            None,
            None,
            &[
                ("AFT_CACHE_DIR", cache.as_os_str()),
                ("HOME", home.as_os_str()),
                ("NPM_FIXTURE", fixture.as_os_str()),
                ("AFT_TEST_DISABLE_LSP_AUTO_INSTALL", OsStr::new("0")),
                ("AFT_TEST_RAW_PATH", OsStr::new("1")),
                ("PATH", OsStr::new(&path)),
            ],
        )
    };

    let mut unrelated = Unrelated(
        Command::new("/bin/sleep")
            .arg("90")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let mut module = spawn();
    let mut stream = accept_module(&listener).await;
    bind_route(&mut stream, &project).await;
    let npm_heartbeat = fixture.join("npm");
    let descendant_heartbeat = fixture.join("descendant");
    wait_until(&stderr, "npm and its child writing", || {
        [&npm_heartbeat, &descendant_heartbeat]
            .iter()
            .all(|path| fs::metadata(path).is_ok_and(|meta| meta.len() >= 4))
    })
    .await;
    let lock = package.join(".aft-installing");
    let owner = fs::read_to_string(&lock).unwrap();
    assert_eq!(
        owner.lines().next(),
        Some(module.pid_i32().to_string().as_str())
    );

    let expected_code = if sigterm {
        // The PID is our own live, unreaped module child. Do not send a group signal.
        assert_eq!(unsafe { libc::kill(module.pid_i32(), libc::SIGTERM) }, 0);
        128 + libc::SIGTERM
    } else {
        send_connection_goodbye(&mut stream).await;
        0
    };
    assert_eq!(
        module.wait_for_exit("module with active npm").code(),
        Some(expected_code)
    );
    let heartbeats = || {
        [
            fs::read(&npm_heartbeat).unwrap(),
            fs::read(&descendant_heartbeat).unwrap(),
        ]
    };
    let at_exit = heartbeats();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        heartbeats(),
        at_exit,
        "npm tree kept writing after AFT exited"
    );
    assert!(
        unrelated.0.try_wait().unwrap().is_none(),
        "shutdown killed an unrelated group"
    );
    assert!(
        !package.join(".aft-installed").exists(),
        "interrupted update left a certificate for a half-written package"
    );

    // Let the next install pass run immediately without waiting for the normal
    // 60-second cadence. Leave the package lock and partial payload untouched.
    fs::write(
        cache.join("last-lsp-autoinstall.json"),
        json!({"lastRunMs": chrono::Utc::now().timestamp_millis() - 61_000}).to_string(),
    )
    .unwrap();
    fs::write(fixture.join("retry"), "").unwrap();
    let mut restarted = spawn();
    let mut stream = accept_module(&listener).await;
    bind_route(&mut stream, &project).await;
    wait_until(
        &stderr,
        "restarted AFT certified the completed install",
        || {
            let version = fs::read(package.join(".aft-installed"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            version.is_some_and(|meta| meta["version"] == VERSION) && !lock.exists()
        },
    )
    .await;
    assert_eq!(
        fs::read_to_string(fixture.join("restarted"))
            .unwrap()
            .trim(),
        restarted.pid_i32().to_string()
    );
    assert_eq!(heartbeats(), at_exit);
    send_connection_goodbye(&mut stream).await;
    assert!(restarted
        .wait_for_exit("module after installing on restart")
        .success());
}

async fn wait_until(stderr: &Path, label: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label}\n{}",
            fs::read_to_string(stderr).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct Unrelated(Child);

impl Drop for Unrelated {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
