use super::super::{
    app_folder, cleanup, owner_lock, prepare_from, PinnedExecutable, StartupSource,
};
use super::fixture::{
    app_fixture_info as info_plist, build_app_fixture, APP_FIXTURE_NAME as APP,
    APP_FIXTURE_PROGRAM as PROGRAM,
};
use super::*;
use std::process::{Command, Output, Stdio};

const LISTED_TEST: &str = "pinned_app_folder_stays_until_its_last_task_ends";

/// A signed app folder around a copy of this test program.
fn build_app(parent: &Path, version: &str) -> PathBuf {
    build_app_fixture(&std::env::current_exe().unwrap(), parent, version)
}

fn run(program: &Path) -> Output {
    Command::new(program)
        .args(["--list", LISTED_TEST])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn assert_starts(program: &Path) {
    let output = run(program);
    assert!(output.status.success(), "{}: {output:?}", program.display());
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 test"));
}

fn hold(app: &Path) -> Result<AppFolder, HoldError> {
    AppFolder::around(&app.join(PROGRAM)).unwrap()
}

/// The pin as a daemon started through `program` makes it.
fn pin(program: &Path, storage: &Path) -> PinnedExecutable {
    prepare_from(storage, &StartupSource::open(program).unwrap()).unwrap()
}

fn assert_version(pin: &PinnedExecutable, version: &str) {
    let contents = pin.directory.join(APP).join("Contents");
    assert_eq!(pin.executable, contents.join("MacOS/ck-aft"));
    assert_eq!(
        std::fs::read_to_string(contents.join("Info.plist")).unwrap(),
        info_plist(version)
    );
    assert_eq!(
        std::fs::read_to_string(contents.join("Resources/current")).unwrap(),
        version
    );
    assert_eq!(seal::check(&pin.directory.join(APP)), Ok(()));
    assert_starts(&pin.executable);
}

#[test]
fn pinned_app_folder_starts_where_a_bare_copy_is_killed() {
    use std::os::unix::process::ExitStatusExt;
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let bin = root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let link = bin.join("ck-aft");
    std::os::unix::fs::symlink(app.join(PROGRAM), &link).unwrap();
    assert_starts(&link);

    let pin = pin(&link, &root.path().join("storage"));
    assert_version(&pin, "1");
    let mode = |path: &str| {
        let path = pin.directory.join(APP).join(path);
        path.metadata().unwrap().mode() & 0o777
    };
    assert_eq!(mode(PROGRAM), 0o500);
    assert_eq!(mode("Contents/Info.plist"), 0o400);
    assert_eq!(mode("Contents"), 0o700);
    assert_eq!(app_folder(&link).unwrap(), app);
    pin.cleanup_at_exit();
    assert!(!pin.directory.exists());

    let bare = root.path().join("bare");
    std::fs::copy(app.join(PROGRAM), &bare).unwrap();
    let output = run(&bare);
    if output.status.success() {
        eprintln!("skipped: this macOS starts a bare copy of an app's program");
    } else {
        assert_eq!(output.status.signal(), Some(libc::SIGKILL), "{output:?}");
    }
}

#[test]
fn pinned_app_folder_replaced_after_the_start_pins_the_started_version() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let next = build_app(&root.path().join("next"), "2");
    let source = StartupSource::open(&app.join(PROGRAM)).unwrap();
    std::fs::remove_dir_all(&app).unwrap();
    std::fs::rename(&next, &app).unwrap();

    let pin = prepare_from(&root.path().join("storage"), &source).unwrap();
    assert_version(&pin, "1");
    pin.cleanup_at_exit();
}

#[test]
fn pinned_app_folder_replaced_while_it_is_read_is_noticed() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let next = build_app(&root.path().join("next"), "2");
    for part in ["Contents/Info.plist", "Contents/Resources/version"] {
        let result = AppFolder::hold_observed(&app, Path::new(PROGRAM), || {
            std::fs::rename(next.join(part), app.join(part)).unwrap();
        });
        assert!(matches!(result, Err(HoldError::Changed(_))), "{part}");
    }
}

/// A placement that replaces the files one by one can be halfway for as long
/// as it likes. No order of its steps may lead to a pin of mixed files.
#[test]
fn pinned_app_folder_never_publishes_a_half_replaced_folder() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let next = build_app(&root.path().join("next"), "2");
    let directory = root.path().join("pin");
    std::fs::create_dir(&directory).unwrap();
    let is_empty = || directory.read_dir().unwrap().next().is_none();
    let info = "Contents/Info.plist";
    let seal = "Contents/_CodeSignature/CodeResources";
    let resource = "Contents/Resources/version";

    for part in [info, seal, resource] {
        let original = std::fs::read(app.join(part)).unwrap();
        std::fs::copy(next.join(part), app.join(part)).unwrap();
        let mixed = hold(&app).unwrap();
        let mut tries = 0;
        let result = mixed.publish_observed(&directory, |_| tries += 1);
        assert!(result.is_err(), "{part}");
        assert!(tries > 1 && is_empty(), "{part}: {tries}");

        // The files that go with the running program arrive a moment later.
        let done = mixed
            .publish_observed(&directory, |_| {
                std::fs::write(app.join(part), &original).unwrap()
            })
            .unwrap();
        assert_starts(&directory.join(done.program_in_copy()));
        std::fs::remove_dir_all(directory.join(APP)).unwrap();
    }

    // The program itself is replaced last: the running version is gone.
    for part in [info, seal, resource] {
        std::fs::rename(next.join(part), app.join(part)).unwrap();
    }
    let mixed = hold(&app).unwrap();
    let mut tries = 0;
    let error = mixed
        .publish_observed(&directory, |_| {
            tries += 1;
            std::fs::rename(next.join(PROGRAM), app.join(PROGRAM)).unwrap();
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains("was replaced"), "{error}");
    assert!(tries == 1 && is_empty(), "{tries}");
}

#[test]
fn pinned_app_folder_repair_restores_the_whole_folder() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let pin = pin(&app.join(PROGRAM), &root.path().join("storage"));
    // Repair must not need the deployed folder, which can hold another version.
    std::fs::remove_dir_all(&app).unwrap();
    let copy = pin.directory.join(APP);
    let damages: [&dyn Fn(); 5] = [
        &|| std::fs::remove_dir_all(&pin.directory).unwrap(),
        &|| std::fs::remove_dir_all(&copy).unwrap(),
        &|| std::fs::remove_file(copy.join("Contents/Info.plist")).unwrap(),
        &|| std::fs::remove_file(copy.join(PROGRAM)).unwrap(),
        &|| std::fs::remove_file(pin.directory.join(super::super::TASK_LEASE)).unwrap(),
    ];
    for damage in damages {
        damage();
        assert_eq!(pin.path().unwrap(), pin.executable);
        assert_version(&pin, "1");
        assert!(pin.directory.join(super::super::OWNER_LOCK).is_file());
        // The app, the owner's lock and the tasks' lease, but no leftovers.
        assert_eq!(pin.directory.read_dir().unwrap().count(), 3);
    }
    pin.cleanup_at_exit();
}

fn end_task(task: &tempfile::TempDir) {
    std::fs::remove_dir_all(task.path().join(super::super::TASK_IMAGE_DIR)).unwrap();
}

#[test]
fn pinned_app_folder_stays_until_its_last_task_ends() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let pin = pin(&app.join(PROGRAM), &root.path().join("storage"));
    std::fs::create_dir(pin.directory.join("shims")).unwrap();
    std::os::unix::fs::symlink(&pin.executable, pin.directory.join("shims/gh")).unwrap();
    let tasks = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let images = tasks
        .each_ref()
        .map(|task| pin.task_image(task.path(), |_| {}).unwrap());
    for image in &images {
        assert_eq!(image.program, pin.executable);
        let own = image.directory.join("aft");
        assert_eq!(std::fs::read_link(&own).unwrap(), pin.executable);
        assert_eq!(
            std::fs::read_link(image.directory.join("shims/gh")).unwrap(),
            own
        );
    }
    let files = pin.directory.join(APP);
    for file in [PROGRAM, "Contents/Info.plist"] {
        let names = files.join(file).metadata().unwrap().nlink();
        assert_eq!(names, 1, "{file} got a second name");
    }

    end_task(&tasks[0]);
    pin.cleanup_at_exit();
    assert_starts(&images[1].directory.join("shims/gh"));

    // This process still lives. Give the pin the name of one that doesn't.
    let run = pin.directory.parent().unwrap();
    let pid = std::process::id();
    let start = crate::process_identity::process_start_time_ms(pid).unwrap();
    let dead = run.join(format!("aft-pinned-{pid}-{}", start - 1));
    std::fs::rename(&pin.directory, &dead).unwrap();
    cleanup(run).unwrap();
    assert!(dead.join(APP).join(PROGRAM).is_file());
    end_task(&tasks[1]);
    cleanup(run).unwrap();
    assert!(!dead.exists());
}

#[test]
fn pinned_app_folder_is_copied_for_a_task_that_cannot_take_a_lease() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let pin = pin(&app.join(PROGRAM), &root.path().join("storage"));
    let task = root.path().join("task");
    std::fs::create_dir(&task).unwrap();
    let program = pin
        .lease_for_task(
            pin.app.as_ref().unwrap(),
            &task,
            |_| {},
            |_, _| Err(io::Error::from_raw_os_error(libc::EXDEV)),
        )
        .unwrap();
    assert_eq!(program, task.join(APP).join(PROGRAM));
    pin.cleanup_at_exit();
    assert!(!pin.directory.exists());
    assert_starts(&program);
}

#[test]
fn pinned_app_folder_deleted_around_a_lease_is_restored_before_the_start() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let pin = pin(&app.join(PROGRAM), &root.path().join("storage"));
    for after_the_link in [false, true] {
        let task = tempfile::tempdir().unwrap();
        let calls = std::cell::Cell::new(0);
        let program = pin
            .lease_for_task(
                pin.app.as_ref().unwrap(),
                task.path(),
                |_| {},
                |from, to| {
                    calls.set(calls.get() + 1);
                    if calls.get() > 1 {
                        return std::fs::hard_link(from, to);
                    }
                    if after_the_link {
                        std::fs::hard_link(from, to)?;
                    }
                    std::fs::remove_dir_all(&pin.directory)?;
                    if after_the_link {
                        Ok(())
                    } else {
                        std::fs::hard_link(from, to)
                    }
                },
            )
            .unwrap();
        assert_eq!((calls.get(), &program), (2, &pin.executable));
        assert_version(&pin, "1");
        let lease = task.path().join(super::super::TASK_LEASE);
        assert_eq!(lease.metadata().unwrap().nlink(), 2);
        pin.cleanup_at_exit();
        assert!(pin.directory.exists(), "the pin went although it is leased");
        std::fs::remove_file(lease).unwrap();
    }
    pin.cleanup_at_exit();
    assert!(!pin.directory.exists());
}

/// Whichever comes first, the daemon's exit or a task's lease: a task that
/// got the pinned program can start it.
#[test]
fn pinned_app_folder_lease_and_exit_cannot_miss_each_other() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let pin = pin(&app.join(PROGRAM), &root.path().join("storage"));
    for _ in 0..50 {
        let task = tempfile::tempdir().unwrap();
        let image = std::thread::scope(|scope| {
            scope.spawn(|| pin.cleanup_at_exit());
            pin.task_image(task.path(), |_| {}).unwrap()
        });
        assert!(image.program.is_file(), "{}", image.program.display());
        assert!(pin.app.as_ref().unwrap().is_whole_in(&pin.directory));
    }
    pin.cleanup_at_exit();
    assert!(!pin.directory.exists());
}

#[test]
fn pinned_app_folder_of_a_dead_daemon_is_removed_whole() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let pid = std::process::id();
    let start = crate::process_identity::process_start_time_ms(pid).unwrap();
    let run = root.path().join("run");
    let dead = run.join(format!("aft-pinned-{pid}-{}", start - 1));
    std::fs::create_dir_all(&dead).unwrap();
    hold(&app).unwrap().publish_in(&dead).unwrap();
    owner_lock(&dead).unwrap().unlock().unwrap();
    cleanup(&run).unwrap();
    assert!(!dead.exists());
}

#[test]
fn pinned_app_folder_that_is_unlike_an_app_falls_back_to_the_program() {
    let root = tempfile::tempdir().unwrap();
    let app = build_app(&root.path().join("deploy"), "1");
    let extra = app.join("Contents/Resources/extra");
    let refused = |expected: &str| {
        match hold(&app) {
            Err(HoldError::Unsuitable(reason)) => assert!(reason.contains(expected), "{reason}"),
            result => panic!("{expected}: {:?}", result.err()),
        }
        let _ = std::fs::remove_file(&extra).or_else(|_| std::fs::remove_dir_all(&extra));
        assert!(hold(&app).is_ok());
    };

    for target in ["/etc/hosts", "../../../../deploy"] {
        std::os::unix::fs::symlink(target, &extra).unwrap();
        refused(" links to ");
    }
    std::fs::File::create(&extra)
        .unwrap()
        .set_len(MAX_BYTES)
        .unwrap();
    refused("bytes beside its program");

    // The program's own size does not count, and neither does its entry.
    std::fs::create_dir(&extra).unwrap();
    let present = list(&app, Path::new(PROGRAM)).unwrap().len();
    for index in present..MAX_ENTRIES + 2 {
        std::fs::write(extra.join(index.to_string()), b"").unwrap();
    }
    assert!(hold(&app).is_ok());
    std::fs::write(extra.join("one-more"), b"").unwrap();
    let pin = pin(&app.join(PROGRAM), &root.path().join("storage"));
    assert_eq!(pin.executable, pin.directory.join("aft"));
    assert!(!pin.directory.join(APP).exists());
    pin.cleanup_at_exit();
    refused("entries beside its program");
}

#[test]
fn pinned_app_folder_trial() {
    let app = PathBuf::from(std::env::var_os("AFT_PIN_TRIAL_APP").unwrap());
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("ck-aft");
    std::os::unix::fs::symlink(app.join(PROGRAM), &bin).unwrap();
    let began = std::time::Instant::now();
    let pin = pin(&bin, &root.path().join("storage"));
    eprintln!(
        "TRIAL pin made in {:?} at {:?}",
        began.elapsed(),
        pin.executable
    );
    let shown = |program: &Path| {
        let output = Command::new(program)
            .args(["gh-shim", "--shim-version"])
            .output()
            .unwrap();
        eprintln!(
            "TRIAL {} -> {:?} {} bytes",
            program.display(),
            output.status,
            output.stdout.len()
        );
        output.status.success()
    };
    let began = std::time::Instant::now();
    eprintln!(
        "TRIAL seal {:?} in {:?}",
        seal::check(&pin.directory.join(APP)),
        began.elapsed()
    );
    assert!(shown(&pin.executable));
    std::fs::remove_dir_all(&pin.directory).unwrap();
    assert!(shown(&pin.path().unwrap()));
    for index in 0..6 {
        let task = tempfile::tempdir().unwrap();
        let began = std::time::Instant::now();
        let image = pin.task_image(task.path(), |_| {}).unwrap();
        let made = began.elapsed();
        let began = std::time::Instant::now();
        assert!(run_quiet(&image.program));
        let direct = began.elapsed();
        let began = std::time::Instant::now();
        assert!(run_quiet(&image.directory.join("aft")));
        eprintln!(
            "TRIAL task {index}: image {made:?}, start {direct:?}, through the task's link {:?}",
            began.elapsed()
        );
    }
    let bare = root.path().join("bare");
    std::fs::copy(app.join(PROGRAM), &bare).unwrap();
    assert!(!shown(&bare));
}

fn run_quiet(program: &Path) -> bool {
    Command::new(program)
        .args(["gh-shim", "--shim-version"])
        .output()
        .unwrap()
        .status
        .success()
}
