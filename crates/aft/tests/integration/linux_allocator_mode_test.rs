use super::subc_detach_test::{
    accept_module, send_connection_goodbye, write_connection_file, write_user_config, ModuleProcess,
};
use super::test_helpers::{aft_binary, subc_pin, AftProcess};
use std::ffi::OsStr;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

// Print the allocator's startup value, live value, and thread count at
// exit. Omit the arena breakdown and cap the count at one for comparison with
// jemalloc's startup enablement, independent of the host's core count.
const STATS_CONF: &str = "stats_print:true,stats_print_opts:mdablxeh,max_background_threads:1";

fn assert_background_threads(label: &str, stderr: &str, startup: bool, enabled: bool) {
    let options = stderr
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("opt.background_thread: "))
        .unwrap_or_else(|| panic!("{label}: no jemalloc options in stderr:\n{stderr}"));
    let threads = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Background threads: "))
        .unwrap_or_else(|| panic!("{label}: no jemalloc thread stats in stderr:\n{stderr}"));
    eprintln!("{label}: {options}; Background threads: {threads}");
    assert_eq!(
        options,
        format!("opt.background_thread: {startup} (background_thread: {enabled})"),
        "{label}"
    );
    assert_eq!(
        threads.split_once(',').unwrap().0,
        if enabled { "1" } else { "0" },
        "{label}"
    );
}

#[test]
fn gh_shim_does_not_start_allocator_threads_by_default() {
    let home = tempfile::tempdir().unwrap();
    for (argv0, args) in [
        ("gh", &["version"][..]),
        ("aft", &["gh-shim", "version"][..]),
    ] {
        for (conf, enabled) in [
            (STATS_CONF.to_owned(), false),
            (format!("{STATS_CONF},background_thread:true"), true),
        ] {
            // With no upstream gh, the shim exits itself. A successful exec
            // would replace the shim process before it could print its stats.
            let output = Command::new(aft_binary::source_binary())
                .arg0(argv0)
                .args(args)
                .env_clear()
                .env("HOME", home.path())
                .env("PATH", home.path())
                .env("MALLOC_CONF", conf)
                .current_dir(home.path())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success());
            assert!(stderr.contains("PATH contains no upstream gh"), "{stderr}");
            assert_background_threads(argv0, &stderr, enabled, enabled);
        }
    }
}

#[test]
fn standalone_server_starts_allocator_threads_unless_malloc_conf_disables_them() {
    for (conf, startup, enabled) in [
        (STATS_CONF.to_owned(), false, true),
        (format!("{STATS_CONF},background_thread:true"), true, true),
        (
            format!("{STATS_CONF},background_thread:false"),
            false,
            false,
        ),
    ] {
        let mut aft = AftProcess::spawn_with_env(&[("MALLOC_CONF", OsStr::new(&conf))]);
        let response = aft.send(r#"{"id":"allocator-ping","command":"ping"}"#);
        assert_eq!(response["id"], "allocator-ping");
        assert_eq!(response["success"], true);
        let (status, stderr) = aft.stderr_output();
        assert!(status.success(), "{status}\n{stderr}");
        assert_background_threads("standalone", &stderr, startup, enabled);
    }
}

#[tokio::test]
async fn supervised_server_starts_allocator_threads() {
    let fixture = tempfile::tempdir().unwrap();
    let config = fixture.path().join("config");
    let storage = fixture.path().join("storage");
    let data = fixture.path().join("data");
    let conn_dir = fixture.path().join("connection");
    std::fs::create_dir(&conn_dir).unwrap();
    write_user_config(&config, &storage);
    let listener = write_connection_file(&conn_dir).await;
    let stderr_path = fixture.path().join("stderr");
    let mut command = Command::new(aft_binary::aft_binary());
    command
        .arg("--subc")
        .arg(conn_dir.join("subc-connection.json"))
        .env("MALLOC_CONF", STATS_CONF)
        .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_DATA_HOME", data)
        .env_remove("AFT_STORAGE_DIR")
        .env_remove("AFT_DATA_HOME")
        .env_remove("SUBC_MODULE_ID")
        .env_remove("SUBC_LAUNCH_NONCE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .process_group(0);
    subc_pin::prepare(&command).unwrap();
    let mut module = ModuleProcess {
        child: command.spawn().unwrap(),
    };
    let mut stream = accept_module(&listener).await;
    send_connection_goodbye(&mut stream).await;
    let status = module.wait_for_exit("supervised allocator check");
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    assert!(status.success(), "{status}\n{stderr}");
    assert_background_threads("--subc", &stderr, false, true);
}
