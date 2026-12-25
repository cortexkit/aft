//! The real folders exist only on macOS, so these tests bring their own open.

use super::*;
use crate::bash_background::{BashShell, HardKill, TaskSlot};
use crate::sandbox_spawn::SpawnPlan;
use std::sync::mpsc::{channel, Sender};

const HOME: &str = "/Users/ada";

fn checks(open: impl Fn(&Path) + Send + Sync + 'static) -> Arc<FolderChecks> {
    FolderChecks::for_test(Path::new(HOME), open)
}

/// An open that hangs until the sender goes away, and the folders it was asked for.
fn hanging() -> (Arc<FolderChecks>, Sender<()>, Arc<Mutex<Vec<PathBuf>>>) {
    let (release, held) = channel::<()>();
    let held = Mutex::new(held);
    let opened = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&opened);
    let checks = checks(move |folder| {
        seen.lock().unwrap().push(folder.to_owned());
        let _ = held.lock().unwrap().recv();
    });
    (checks, release, opened)
}

fn until(what: &str, done: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < limit, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_limits_are_the_approved_ones() {
    assert_eq!(SILENCE.as_secs(), 20);
    assert_eq!(ANSWER_WITHIN.as_secs(), 2);
    assert_eq!(AGAIN_AFTER.as_secs(), 300);
}

#[test]
fn only_guarded_folders_are_found_in_a_command() {
    let checks = checks(|_| panic!("reading the command opens nothing"));
    let found = |command: &str, workdir: &str| checks.guarded_folders(command, Path::new(workdir));
    let one = |folder: &str| vec![PathBuf::from(folder)];
    assert_eq!(found("make", "/Volumes/Backup/src"), one("/Volumes/Backup"));
    for command in [
        "ls /Volumes/Backup/photos",
        "tar -cf /Volumes/Backup/a.tar .",
        "dd of=/Volumes/Backup/image",
        "cat<'/Volumes/Backup/a b'",
        "cp --target=/Volumes/Backup/x a; sync",
        "ls ../../Volumes/Backup",
    ] {
        assert_eq!(
            found(command, "/work/app"),
            one("/Volumes/Backup"),
            "{command}"
        );
    }
    assert_eq!(
        found(r#"ls "/Volumes/My Disk" /Volumes/Second\ Disk"#, "/work"),
        ["/Volumes/My Disk", "/Volumes/Second Disk"].map(PathBuf::from)
    );
    for (command, folder) in [
        ("ls ~/Downloads", "/Users/ada/Downloads"),
        ("ls ~/downloads/x", "/Users/ada/Downloads"),
        ("ls $HOME/Documents/a", "/Users/ada/Documents"),
        ("ls \"${HOME}/Desktop\"", "/Users/ada/Desktop"),
        ("ls Desktop/a", "/Users/ada/Desktop"),
        (
            "ls '/Users/ada/Library/Mobile Documents/com~apple~CloudDocs/a'",
            "/Users/ada/Library/Mobile Documents/com~apple~CloudDocs",
        ),
    ] {
        assert_eq!(found(command, HOME), one(folder), "{command}");
    }
    for command in [
        "ls /Volumes",
        "ls /tmp/Volumes/x /work/Downloads",
        "ls ~/Library/Caches ~/code ~other/Downloads",
        "ls ~/Downloads/../code",
        "echo done",
    ] {
        assert!(found(command, "/work").is_empty(), "{command}");
    }
}

#[test]
fn a_folder_is_opened_once_at_a_time_and_once_in_five_minutes() {
    let folder = Path::new("/Volumes/Backup");
    let start = Instant::now();
    let (checks, release, opened) = hanging();
    assert!(checks.ask(folder, start));
    until("the open starts", || opened.lock().unwrap().len() == 1);
    // While it hangs, another command joins it, however long it takes.
    for later in [1, 299, 301, 10_000] {
        let now = start + Duration::from_secs(later);
        assert!(checks.ask(folder, now));
        assert!(checks.unanswered(folder, now));
    }
    assert_eq!(opened.lock().unwrap().len(), 1);
    drop(release);
    until("the folder answers", || !checks.unanswered(folder, start));
    assert!(!checks.ask(folder, start + Duration::from_secs(299)));
    assert_eq!(opened.lock().unwrap().len(), 1);
    assert!(checks.ask(folder, start + Duration::from_secs(300)));
    until("the folder is opened again", || {
        opened.lock().unwrap().len() == 2
    });
    // Another folder has its own limit.
    assert!(checks.ask(Path::new("/Volumes/Other"), start));
}

#[test]
fn a_folder_gets_its_time_to_answer() {
    let (mut checks, _release, _) = hanging();
    Arc::get_mut(&mut checks).unwrap().answer_within = ANSWER_WITHIN;
    let folder = Path::new("/Volumes/Backup");
    let start = Instant::now();
    assert!(!checks.unanswered(folder, start));
    assert!(checks.ask(folder, start));
    assert!(!checks.unanswered(folder, start + Duration::from_millis(1_999)));
    assert!(checks.unanswered(folder, start + ANSWER_WITHIN));
}

struct Command {
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
    _dir: tempfile::TempDir,
}

impl Command {
    fn start(command: &str, checks: Arc<FolderChecks>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        registry.set_folder_checks_for_test(checks);
        let task_id = registry
            .spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed,
                command,
                BashShell::Bash,
                crate::bash_background::resolve_shell_path(false, BashShell::Bash).unwrap(),
                "session".into(),
                dir.path().to_owned(),
                HashMap::new(),
                HardKill::After(Duration::from_secs(60)),
                None,
                dir.path().join("storage"),
                TaskSlot::Foreground,
                false,
                false,
                Some(dir.path().to_owned()),
            )
            .unwrap();
        let task = registry.task(&task_id).unwrap();
        Self {
            registry,
            task,
            _dir: dir,
        }
    }

    fn line(&self) -> Option<String> {
        self.registry
            .take_folder_wait_line(&self.task.task_id, "session")
    }
}

impl Drop for Command {
    fn drop(&mut self) {
        let _ = self.registry.kill(&self.task.task_id, "session");
        self.registry.shutdown();
    }
}

#[test]
fn a_command_that_waits_for_a_folder_gets_the_line_once() {
    let (checks, release, opened) = hanging();
    let command = Command::start("sleep 60 # /Volumes/Backup/photos", checks);
    // Nobody calls the check here: the watchdog finds the silent command.
    until("the folder is opened", || opened.lock().unwrap().len() == 1);
    assert_eq!(opened.lock().unwrap()[0], Path::new("/Volumes/Backup"));
    assert_eq!(
        command
            .registry
            .take_folder_wait_line(&command.task.task_id, "another session"),
        None
    );
    until("the watchdog notes the open", || {
        command.registry.inner.folder_waits.commands()[&command.task.task_id]
            .opened
            .len()
            == 1
    });
    assert_eq!(
        command.line().as_deref(),
        Some("The command is still waiting for macOS to allow access to /Volumes/Backup. A permission window may be open on the computer. Ask the person to look.")
    );
    assert_eq!(command.line(), None, "once per command");
    drop(release);
}

#[test]
fn a_folder_that_answers_gives_no_line() {
    let answered = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&answered);
    let checks = checks(move |_| done.store(true, Ordering::SeqCst));
    let command = Command::start("sleep 60 # /Volumes/Backup", Arc::clone(&checks));
    until("the folder is opened", || answered.load(Ordering::SeqCst));
    until("the answer is noted", || {
        !checks.unanswered(Path::new("/Volumes/Backup"), Instant::now())
    });
    assert_eq!(command.line(), None);
}

#[test]
fn a_command_that_prints_or_names_no_guarded_folder_opens_nothing() {
    let (mut checks, _release, opened) = hanging();
    Arc::get_mut(&mut checks).unwrap().silence = SILENCE;
    let printing = Command::start("sleep 60 # /Volumes/Backup", checks);
    printing.registry.check_guarded_folders(&printing.task);
    assert!(
        opened.lock().unwrap().is_empty(),
        "20 seconds haven't passed"
    );
    let (checks, _release, opened) = hanging();
    let plain = Command::start("sleep 60", checks);
    until("the watchdog looked at the command", || {
        plain
            .registry
            .inner
            .folder_waits
            .commands()
            .contains_key(&plain.task.task_id)
    });
    assert!(opened.lock().unwrap().is_empty());
    assert_eq!(plain.line(), None);
}

#[test]
fn output_ends_the_silence() {
    let (checks, _release, _) = hanging();
    let command = Command::start("sleep 60 # /Volumes/Backup", checks);
    let hour = Duration::from_secs(3_600);
    let old = filetime::FileTime::from_system_time(SystemTime::now() - hour);
    for path in [&command.task.paths.stdout, &command.task.paths.stderr] {
        filetime::set_file_mtime(path, old).unwrap();
    }
    until("the command runs for a moment", || {
        command.task.started.elapsed() > Duration::from_millis(50)
    });
    assert!(silent_for(&command.task, Duration::from_millis(50)));
    let now = filetime::FileTime::from_system_time(SystemTime::now() + hour);
    filetime::set_file_mtime(&command.task.paths.stdout, now).unwrap();
    assert!(!silent_for(&command.task, Duration::from_millis(50)));
}
