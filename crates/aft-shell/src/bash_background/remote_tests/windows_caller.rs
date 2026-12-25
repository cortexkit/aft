//! A caller on Windows: ck-motor's recorded answers to one, and checkouts in
//! folders that are easy to get wrong there. All but the tests of files held
//! open run on every system.

use super::*;
use crate::exec_remote::windows_caller_fixture::sample;
use crate::exec_remote::wire_fixture::{daemon_with_capabilities, Daemon};

const RETURNED: &str = "dist/shop.txt";

async fn recorded(name: &'static str) -> Daemon {
    daemon_with_capabilities(Script::WindowsCaller(name), RETURN_CLAIMS, 1).await
}

/// Run a command with `runon` in `project`, with the task's files elsewhere.
fn run_in(
    registry: &BgTaskRegistry,
    project: &Path,
    storage: &Path,
    daemon: &Daemon,
    return_paths: &[&str],
) -> String {
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    launch.return_paths = return_paths.iter().map(|path| path.to_string()).collect();
    registry
        .spawn_remote(
            launch,
            SpawnPlan::Unsandboxed,
            "cargo build --release",
            resolve_posix_shell(),
            "session".into(),
            project.into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.into(),
            crate::bash_background::TaskSlot::Background { max: 10 },
            true,
            false,
            Some(project.into()),
        )
        .unwrap()
}

/// A folder with what AFT reads to recognise a checkout. Git itself can't make
/// one below a long path on Windows without a setting.
fn checkout(folder: PathBuf) -> PathBuf {
    fs::create_dir_all(folder.join(".git")).unwrap();
    folder
}

#[tokio::test]
async fn a_recorded_run_places_its_file_and_names_the_other_change() {
    let daemon = recorded("run").await;
    let dir = tempfile::tempdir().unwrap();
    let project = checkout(dir.path().join("shop"));
    let registry = registry();
    let task = run_in(&registry, &project, dir.path(), &daemon, &[RETURNED]);
    let done = terminal(&registry, &task).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    assert_eq!(fs::read(project.join(RETURNED)).unwrap(), b"ready\n");
    for expected in [
        // The runner has already named the real folder.
        "C:/Users/Ana/shop/src/main.rs:3:9",
        "  dist/shop.txt: returned (6 bytes)",
        "NOT copied back:\n  Cargo.lock",
    ] {
        assert!(done.output_preview.contains(expected), "{done:?}");
    }
    assert_eq!(done.output_preview.matches(RETURNED).count(), 1, "{done:?}");
}

#[tokio::test]
async fn a_recorded_refusal_of_a_network_folder_passes_its_sentence_on() {
    let daemon = recorded("refused-network-folder").await;
    let dir = tempfile::tempdir().unwrap();
    let project = checkout(dir.path().join("shop"));
    let registry = registry();
    let task = run_in(&registry, &project, dir.path(), &daemon, &[]);
    let done = terminal(&registry, &task).await;
    let refusal = done.remote_refusal.expect("the runner's refusal");
    let sample = sample("refused-network-folder");
    let detail = sample["records"][0]["refusal_detail"].as_str().unwrap();
    assert!(refusal.message.contains(detail), "{refusal:?}");
    assert!(
        refusal.message.contains("command was not run"),
        "{refusal:?}"
    );
    assert_eq!(exec_runs(&daemon).len(), 1, "a refusal is final");
}

#[tokio::test]
async fn checkouts_in_awkward_folders_are_sent_and_get_their_files_back() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().real_path().unwrap();
    let long: PathBuf = (0..5).map(|_| "a-long-folder-name-".repeat(3)).collect();
    for folder in [
        PathBuf::from("my shop"),
        PathBuf::from("Büro-日本"),
        long.clone(),
    ] {
        let project = checkout(base.join(&folder));
        let daemon = recorded("run").await;
        let registry = registry();
        let task = run_in(&registry, &project, dir.path(), &daemon, &[RETURNED]);
        let done = terminal(&registry, &task).await;
        assert_eq!(done.exit_code, Some(0), "{folder:?}: {done:?}");
        assert_eq!(fs::read(project.join(RETURNED)).unwrap(), b"ready\n");
        let request = exec_runs(&daemon).remove(0);
        assert_eq!(request["return_paths"], serde_json::json!([RETURNED]));
        for field in ["cwd", "workspace_key", "repository_root"] {
            let sent = request[field].as_str().unwrap();
            assert_eq!(
                Path::new(sent).real_path().unwrap(),
                project,
                "{folder:?}: {field}"
            );
            assert_eq!(
                sent.starts_with(r"\\?\"),
                cfg!(windows) && folder == long,
                "{field}: {sent}"
            );
        }
    }
}

#[tokio::test]
async fn a_job_in_an_awkward_folder_can_be_cancelled() {
    let daemon = daemon(Script::Cancel, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let project = checkout(dir.path().join("Büro shop"));
    let registry = registry();
    let task = run_in(&registry, &project, dir.path(), &daemon, &[]);
    wait_for("the runner must accept the job", || {
        registry
            .remote_progress(&task, "session")
            .and_then(|progress| progress.job_id)
    })
    .await;
    let killing = registry.clone();
    let done = tokio::task::spawn_blocking(move || killing.kill(&task, "session").unwrap())
        .await
        .unwrap();
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert_eq!(cancel_requests(&daemon).len(), 1);
}

#[tokio::test]
async fn a_restart_attaches_to_a_job_in_an_awkward_folder_and_places_its_file() {
    let daemon = recorded("run").await;
    let dir = tempfile::tempdir().unwrap();
    let project = checkout(dir.path().join("Büro shop"));
    let (original, task, paths) =
        persist_accepted_with_snapshot(&project, daemon.connection.clone(), "cargo build");
    original.detach();
    drop(original);
    let mut saved = read_task(&paths.json).unwrap();
    saved.remote.as_mut().unwrap().return_paths = vec![RETURNED.into()];
    write_task(&paths.json, &saved).unwrap();

    let restarted = registry();
    restarted.replay_session(&project, "session").unwrap();
    let done = terminal(&restarted, &task).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    assert_eq!(fs::read(project.join(RETURNED)).unwrap(), b"ready\n");
    let log = daemon.log.lock().unwrap();
    let count = |method: &str| log.iter().filter(|(_, b)| b["method"] == method).count();
    assert_eq!((count("exec.attach"), count("exec.run")), (1, 0));
}

#[cfg(windows)]
mod held_files {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    const SHARE_READ_AND_WRITE: u32 = 1 | 2;

    /// Copy a file back over one that a program holds open with `share`.
    async fn returned_over_a_held_file(share: u32) -> (BgTaskSnapshot, Vec<u8>) {
        let daemon = recorded("run").await;
        let dir = tempfile::tempdir().unwrap();
        let project = checkout(dir.path().join("shop"));
        let local = project.join(RETURNED);
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, "older").unwrap();
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(&local)
            .unwrap();
        let registry = registry();
        let task = run_in(&registry, &project, dir.path(), &daemon, &[RETURNED]);
        let done = terminal(&registry, &task).await;
        drop(holder);
        let names = fs::read_dir(local.parent().unwrap()).unwrap().count();
        assert_eq!(names, 1, "nothing else is left in the folder");
        (done, fs::read(&local).unwrap())
    }

    #[tokio::test]
    async fn a_file_an_editor_has_open_gets_the_returned_contents() {
        let (done, contents) = returned_over_a_held_file(SHARE_READ_AND_WRITE).await;
        assert_eq!(contents, b"ready\n", "{done:?}");
        assert!(
            done.output_preview
                .contains("  dist/shop.txt: returned (6 bytes)"),
            "{done:?}"
        );
    }

    #[tokio::test]
    async fn a_file_a_program_keeps_for_itself_stays_and_the_result_says_so() {
        let (done, contents) = returned_over_a_held_file(0).await;
        assert_eq!(contents, b"older", "{done:?}");
        assert!(
            done.output_preview
                .contains("  dist/shop.txt: not returned (could not write it here: "),
            "{done:?}"
        );
        assert_eq!(done.exit_code, Some(0), "the command itself succeeded");
    }
}

/// A drive letter that leads to `folder` until this is dropped.
#[cfg(windows)]
struct Drive(String);

#[cfg(windows)]
impl Drive {
    fn to(folder: &Path) -> Self {
        let folder = crate::windows_path::normalize_windows_path(folder);
        for letter in ('G'..='Y').rev() {
            let drive = format!("{letter}:");
            if Path::new(&format!(r"{drive}\")).exists() {
                continue;
            }
            let made = std::process::Command::new("subst")
                .arg(&drive)
                .arg(&folder)
                .status();
            if made.is_ok_and(|status| status.success()) {
                return Self(drive);
            }
        }
        panic!("no drive letter could be used");
    }
}

#[cfg(windows)]
impl Drop for Drive {
    fn drop(&mut self) {
        let _ = std::process::Command::new("subst")
            .args([&self.0, "/D"])
            .status();
    }
}

#[cfg(windows)]
#[tokio::test]
async fn a_checkout_on_another_drive_is_sent_and_gets_its_file_back() {
    let daemon = recorded("run").await;
    let dir = tempfile::tempdir().unwrap();
    let real = checkout(dir.path().join("shop"));
    let drive = Drive::to(dir.path());
    let project = PathBuf::from(format!(r"{}\shop", drive.0));
    let registry = registry();
    let task = run_in(&registry, &project, dir.path(), &daemon, &[RETURNED]);
    let done = terminal(&registry, &task).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    assert_eq!(fs::read(real.join(RETURNED)).unwrap(), b"ready\n");
    let request = exec_runs(&daemon).remove(0);
    assert_eq!(request["cwd"], project.to_str().unwrap());
}
