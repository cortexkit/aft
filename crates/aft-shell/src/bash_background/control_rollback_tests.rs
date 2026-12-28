use super::*;
use crate::bash_background::registry::{BgTaskRegistry, BgTaskSnapshot};
use crate::bash_background::{BashShell, BgTaskStatus, HardKill, TaskSlot};
use crate::config::SandboxMode;
use crate::sandbox_profile::SandboxProfile;
use std::time::{Duration, Instant};

const SESSION: &str = "control-rollback";
const UNDO_LINE: &str =
    "AFT undid changes to project control files, which worker commands can't change:";
const UNRESTORED_LINE: &str = "AFT could not restore these project control paths; ask the agent that started you to check them:";

struct Fixture {
    _temp: tempfile::TempDir,
    project: PathBuf,
    storage: PathBuf,
    private_temp: PathBuf,
    extra_write_roots: Vec<PathBuf>,
    registry: BgTaskRegistry,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let storage = temp.path().join("storage");
        let private_temp = temp.path().join("private");
        for dir in [&project, &storage, &private_temp] {
            fs::create_dir(dir).unwrap();
        }
        Self {
            _temp: temp,
            project,
            storage,
            private_temp,
            extra_write_roots: Vec::new(),
            registry: BgTaskRegistry::default(),
        }
    }

    fn start(
        &self,
        command: &str,
        mode: SandboxMode,
        background: bool,
        timeout: Duration,
    ) -> String {
        // The test launcher executes the production wrapper without applying
        // read-only mounts, so the command can make changes for AFT to undo.
        fs::write(self.project.join("sandbox-launch"), b"while [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = -- ]; then shift; exec \"$@\"; fi\n  shift\ndone\nexit 78\n").unwrap();
        let roots = std::iter::once(self.project.clone())
            .chain(self.extra_write_roots.iter().cloned())
            .collect();
        let mut profile = SandboxProfile::build(
            roots,
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            self.private_temp.clone(),
        )
        .unwrap();
        profile.mode = mode;
        profile.worker_jail = true;
        self.registry
            .spawn_with_shell_in_slot(
                SpawnPlan::launcher_for_test(profile, PathBuf::from("/bin/sh")),
                command,
                BashShell::Bash,
                PathBuf::from("/bin/bash"),
                SESSION.into(),
                self.project.clone(),
                Default::default(),
                HardKill::After(timeout),
                None,
                self.storage.clone(),
                if background {
                    TaskSlot::Background { max: 1 }
                } else {
                    TaskSlot::Foreground
                },
                background,
                false,
                Some(self.project.clone()),
            )
            .unwrap()
    }

    fn wait(&self, id: &str) -> BgTaskSnapshot {
        until(|| {
            let snapshot = self.registry.status(
                id,
                SESSION,
                Some(&self.project),
                Some(&self.storage),
                4096,
            )?;
            snapshot.info.status.is_terminal().then_some(snapshot)
        })
    }

    fn capture(&self) -> Capture {
        Capture::start(
            [self.project.as_path()],
            &self.project,
            Some(&self.project),
            Some(tempfile::tempfile_in(&self.private_temp).unwrap()),
        )
    }
}

fn until<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "task did not settle");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn settings_protection_notice_uses_the_settings_left_after_project_control_rollback() {
    use aft_base::settings_notes::{expect_command, Note, Recording, Reporter};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct Notes(AtomicUsize);

    impl Reporter for Notes {
        fn report(&self, _: Note) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        fn protection_on(&self) -> bool {
            true
        }
    }

    let f = Fixture::new();
    let folder = f.project.join(".cortexkit");
    fs::create_dir(&folder).unwrap();
    let restored = folder.join("aft.jsonc");
    let surviving = folder.join("sample.jsonc");
    fs::write(&restored, "original").unwrap();
    let notes = Arc::new(Notes::default());
    let _recording = Recording::start(notes.clone(), f.project.join("personal"));

    expect_command(&[], &[], std::slice::from_ref(&restored), None);
    let id = f.start(
        "printf changed > .cortexkit/aft.jsonc",
        SandboxMode::Standard,
        false,
        Duration::from_secs(10),
    );
    let done = f.wait(&id);
    assert_eq!(fs::read_to_string(&restored).unwrap(), "original");
    assert!(!done.settings_protection_notice);
    assert_eq!(notes.0.load(Ordering::Relaxed), 0);

    expect_command(&[], &[], &[restored.clone(), surviving.clone()], None);
    let id = f.start(
        "printf changed > .cortexkit/aft.jsonc; printf keep > .cortexkit/sample.jsonc",
        SandboxMode::Standard,
        false,
        Duration::from_secs(10),
    );
    let done = f.wait(&id);
    assert_eq!(fs::read_to_string(restored).unwrap(), "original");
    assert_eq!(fs::read_to_string(surviving).unwrap(), "keep");
    assert!(done.settings_protection_notice);
    assert_eq!(notes.0.load(Ordering::Relaxed), 1);
}

#[test]
fn project_control_rollback_foreground_restores_creates_deletes_and_nested_files() {
    let f = Fixture::new();
    fs::create_dir(f.project.join(".vscode")).unwrap();
    fs::write(f.project.join(".vscode/tasks.json"), "original task").unwrap();
    fs::write(f.project.join(".bashrc"), "original shell").unwrap();
    let command = "printf new > .mcp.json; printf new > .vscode/tasks.json; rm .bashrc; mkdir .idea; printf new > .idea/extra; printf keep > ordinary";
    let id = f.start(
        command,
        SandboxMode::Standard,
        false,
        Duration::from_secs(10),
    );
    let done = f.wait(&id);
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    assert_eq!(
        done.output_preview.trim(),
        format!("{UNDO_LINE} .bashrc, .idea, .idea/extra, .mcp.json, .vscode/tasks.json.")
    );
    assert!(!f.project.join(".mcp.json").exists());
    assert!(!f.project.join(".idea").exists());
    assert_eq!(
        fs::read_to_string(f.project.join(".vscode/tasks.json")).unwrap(),
        "original task"
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".bashrc")).unwrap(),
        "original shell"
    );
    assert_eq!(
        fs::read_to_string(f.project.join("ordinary")).unwrap(),
        "keep"
    );
}

#[test]
fn project_control_rollback_background_reports_an_oversize_original() {
    let f = Fixture::new();
    fs::write(f.project.join(".mcp.json"), vec![b'x'; COPY_LIMIT + 1]).unwrap();
    let id = f.start(
        "printf changed > .mcp.json; printf new > .envrc",
        SandboxMode::Strict,
        true,
        Duration::from_secs(10),
    );
    let completion = until(|| {
        f.registry
            .pending_completions_for_session(SESSION)
            .into_iter()
            .find(|completion| completion.task_id == id)
    });
    assert_eq!(
        completion.output_preview.trim(),
        format!("{UNDO_LINE} .envrc.\n{UNRESTORED_LINE} .mcp.json.")
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "changed"
    );
    assert!(!f.project.join(".envrc").exists());
}

#[test]
fn project_control_rollback_killed_and_timed_out_tasks_restore_before_reply() {
    for kill in [true, false] {
        let f = Fixture::new();
        let id = f.start(
            "printf new > .mcp.json; touch ready; exec sleep 60",
            SandboxMode::Strict,
            true,
            if kill {
                Duration::from_secs(20)
            } else {
                Duration::from_secs(2)
            },
        );
        until(|| f.project.join("ready").is_file().then_some(()));
        let snapshot = if kill {
            f.registry
                .kill_relaxed(&id, &f.project, &f.storage)
                .unwrap()
        } else {
            f.wait(&id)
        };
        assert_eq!(
            snapshot.info.status,
            if kill {
                BgTaskStatus::Killed
            } else {
                BgTaskStatus::TimedOut
            },
            "{snapshot:?}"
        );
        assert!(
            snapshot
                .output_preview
                .contains(&format!("{UNDO_LINE} .mcp.json.")),
            "{snapshot:?}"
        );
        assert!(!f.project.join(".mcp.json").exists());
    }
}

#[test]
fn project_control_rollback_terminal_finisher_restores_with_publication_parked() {
    let f = Fixture::new();
    let control = f.project.join(".mcp.json");
    fs::write(&control, "original").unwrap();
    let id = f.start(
        "printf changed > .mcp.json; while [ ! -f finish ]; do sleep 0.02; done",
        SandboxMode::Strict,
        true,
        Duration::from_secs(60),
    );
    let task = f.registry.task_for_test(&id).unwrap();
    let (observed, release) =
        crate::bash_background::registry::test_support::ordering::pause_ordering_publication(&task);
    fs::write(f.project.join("finish"), "").unwrap();
    observed.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(fs::read_to_string(&control).unwrap(), "changed");

    // The usual publisher has recorded the exit but has not started rollback.
    // Exercise the alternate finisher without letting a status snapshot settle
    // the rollback first, as the normal kill reply path would.
    crate::bash_background::registry::test_support::finish_terminal_transition(&f.registry, &task)
        .unwrap();
    assert_eq!(fs::read_to_string(&control).unwrap(), "original");
    release.send(()).unwrap();
}

#[test]
fn project_control_rollback_refuses_incomplete_census_and_later_edit() {
    let f = Fixture::new();
    fs::write(f.project.join(".mcp.json"), "baseline").unwrap();
    let mut capture = f.capture();
    let (root, before) = capture.roots.pop().unwrap().before.unwrap();
    fs::write(f.project.join(".mcp.json"), "worker").unwrap();
    let after = Scanner::run(&root, &before);
    fs::write(f.project.join(".mcp.json"), "later").unwrap();
    let mut result = Changes::default();
    result.undo(
        &root,
        before,
        after,
        capture.archive.as_ref(),
        Some(&f.project),
        Some(&root),
    );
    assert_eq!(
        result.note(&f.project).unwrap(),
        format!("{UNRESTORED_LINE} .mcp.json.")
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "later"
    );

    let deep = (0..=MAX_CONTROL_DEPTH).fold(f.project.join(".vscode"), |path, _| path.join("dir"));
    fs::create_dir_all(deep).unwrap();
    let capture = f.capture();
    fs::write(f.project.join(".mcp.json"), "no validated baseline").unwrap();
    assert_eq!(
        capture.finish(true, Some(&f.storage)).unwrap(),
        format!("{UNRESTORED_LINE} {}.", f.project.display())
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "no validated baseline"
    );
}

#[test]
fn project_control_rollback_restores_an_intermediate_link() {
    let f = Fixture::new();
    std::os::unix::fs::symlink("alias.json", f.project.join(".mcp.json")).unwrap();
    let alias = f.project.join("alias.json");
    std::os::unix::fs::symlink("original.json", &alias).unwrap();
    fs::write(f.project.join("original.json"), "original").unwrap();
    let capture = f.capture();
    fs::rename(&alias, f.project.join("moved.json")).unwrap();
    assert_eq!(
        capture.finish(true, Some(&f.storage)).unwrap(),
        format!("{UNDO_LINE} alias.json.")
    );
    assert_eq!(
        fs::read_link(&alias).unwrap(),
        PathBuf::from("original.json")
    );
    assert_eq!(fs::read_to_string(&alias).unwrap(), "original");
}

#[test]
fn project_control_rollback_tracks_links_above_the_listed_control() {
    let f = Fixture::new();
    fs::create_dir(f.project.join("controls")).unwrap();
    fs::write(f.project.join("controls/settings.json"), "original").unwrap();
    fs::write(f.project.join("controls/ordinary"), "untouched").unwrap();
    std::os::unix::fs::symlink("alias", f.project.join(".claude")).unwrap();
    std::os::unix::fs::symlink("controls", f.project.join("alias")).unwrap();
    let capture = f.capture();
    fs::remove_file(f.project.join("alias")).unwrap();
    fs::write(f.project.join("controls/settings.json"), "changed").unwrap();
    fs::write(f.project.join("controls/ordinary"), "keep").unwrap();
    assert_eq!(
        capture.finish(true, Some(&f.storage)).unwrap(),
        format!("{UNDO_LINE} alias, controls/settings.json.")
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".claude/settings.json")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(f.project.join("controls/ordinary")).unwrap(),
        "keep"
    );
}

#[test]
fn project_control_rollback_restores_after_registry_restart() {
    let mut f = Fixture::new();
    f.registry.leave_tasks_unwatched_for_test();
    fs::write(f.project.join(".mcp.json"), "baseline").unwrap();
    let id = f.start(
        "printf changed > .mcp.json; printf new > .envrc; touch ready; exec sleep 60",
        SandboxMode::Standard,
        true,
        Duration::from_secs(30),
    );
    until(|| f.project.join("ready").is_file().then_some(()));
    let paths = task_paths(&f, &id);
    for name in [store::ARCHIVE, store::MANIFEST] {
        assert_eq!(
            fs::metadata(paths.control_dir.join(name)).unwrap().mode() & 0o777,
            0o600
        );
    }

    drop(std::mem::take(&mut f.registry));
    f.registry
        .replay_live_task_for_test(&f.storage, SESSION, &id);
    let snapshot = f
        .registry
        .kill_relaxed(&id, &f.project, &f.storage)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed, "{snapshot:?}");
    assert_eq!(
        snapshot.output_preview.trim(),
        format!("{UNDO_LINE} .envrc, .mcp.json.")
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "baseline"
    );
    assert!(!f.project.join(".envrc").exists());
    assert!(!paths.control_dir.join(store::ARCHIVE).exists());
    assert!(!paths.control_dir.join(store::MANIFEST).exists());
}

#[test]
fn project_control_rollback_reports_missing_or_invalid_capture_after_restart() {
    for missing in [true, false] {
        let mut f = Fixture::new();
        f.registry.leave_tasks_unwatched_for_test();
        let id = f.start(
            "printf new > .mcp.json; touch ready; exec sleep 60",
            SandboxMode::Standard,
            true,
            Duration::from_secs(30),
        );
        until(|| f.project.join("ready").is_file().then_some(()));
        let paths = task_paths(&f, &id);
        let manifest = paths.control_dir.join(store::MANIFEST);
        if missing {
            fs::remove_file(&manifest).unwrap();
            fs::remove_file(paths.control_dir.join(store::ARCHIVE)).unwrap();
        } else {
            fs::write(&manifest, "not a manifest").unwrap();
        }
        drop(std::mem::take(&mut f.registry));
        f.registry
            .replay_live_task_for_test(&f.storage, SESSION, &id);
        let snapshot = f
            .registry
            .kill_relaxed(&id, &f.project, &f.storage)
            .unwrap();
        assert_eq!(
            snapshot.output_preview.trim(),
            format!("{UNRESTORED_LINE} {}.", f.project.display())
        );
        assert_eq!(
            fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
            "new"
        );
        assert!(!manifest.exists());
        assert!(!paths.control_dir.join(store::ARCHIVE).exists());
    }
}

#[test]
fn project_control_rollback_finishes_before_publishing_a_replayed_exit() {
    let mut f = Fixture::new();
    f.registry.leave_tasks_unwatched_for_test();
    fs::write(f.project.join(".mcp.json"), "baseline").unwrap();
    let id = f.start(
        "printf changed > .mcp.json",
        SandboxMode::Strict,
        true,
        Duration::from_secs(30),
    );
    let paths = task_paths(&f, &id);
    until(|| super::super::persistence::read_exit_marker(&paths).unwrap());
    drop(std::mem::take(&mut f.registry));

    f.registry
        .replay_live_task_for_test(&f.storage, SESSION, &id);
    let completion = f
        .registry
        .pending_completions_for_session(SESSION)
        .into_iter()
        .find(|completion| completion.task_id == id)
        .unwrap();
    assert_eq!(
        completion.output_preview.trim(),
        format!("{UNDO_LINE} .mcp.json.")
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "baseline"
    );
    assert!(!paths.control_dir.join(store::ARCHIVE).exists());
    assert!(!paths.control_dir.join(store::MANIFEST).exists());
}

fn task_paths(f: &Fixture, id: &str) -> super::super::persistence::TaskPaths {
    super::super::persistence::resolve_task(&f.storage, SESSION, id)
        .unwrap()
        .paths
}

#[test]
fn project_control_rollback_restores_only_the_authenticated_checkout_after_restart() {
    use crate::sandbox_spawn::{with_authenticated_principal, PrincipalTrust};
    let mut f = Fixture::new();
    f.registry.leave_tasks_unwatched_for_test();
    let checkout = f._temp.path().join("worker-checkout");
    fs::create_dir(&checkout).unwrap();
    f.extra_write_roots.push(checkout.clone());
    fs::write(checkout.join(".mcp.json"), "worker baseline").unwrap();
    fs::write(f.project.join(".mcp.json"), "head baseline").unwrap();
    let principal = AuthenticatedPrincipal::RouteBind {
        trust: PrincipalTrust::FirstParty,
        route_channel: 1,
        route_epoch: 1,
        project_root: checkout.clone(),
        harness: "opencode".into(),
        session_id: SESSION.into(),
        principal_id: None,
    };
    let id = with_authenticated_principal(principal, || {
        f.start(
        "printf changed > .mcp.json; printf changed > ../worker-checkout/.mcp.json; touch ready; exec sleep 60",
        SandboxMode::Strict,
        true,
        Duration::from_secs(30),
    )
    });
    until(|| f.project.join("ready").is_file().then_some(()));
    drop(std::mem::take(&mut f.registry));
    f.registry
        .replay_live_task_for_test(&f.storage, SESSION, &id);
    let snapshot = f
        .registry
        .kill_relaxed(&id, &f.project, &f.storage)
        .unwrap();
    assert_eq!(
        snapshot.output_preview.trim(),
        format!(
            "{UNDO_LINE} .mcp.json.\n{UNRESTORED_LINE} {}.",
            f.project.join(".mcp.json").display()
        )
    );
    assert_eq!(
        fs::read_to_string(checkout.join(".mcp.json")).unwrap(),
        "worker baseline"
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "changed"
    );
}

#[test]
fn project_control_rollback_reports_external_target_but_restores_local_controls() {
    let f = Fixture::new();
    let sibling = f._temp.path().join("sibling");
    fs::create_dir_all(sibling.join("settings")).unwrap();
    std::os::unix::fs::symlink(sibling.join("settings"), f.project.join(".vscode")).unwrap();
    std::os::unix::fs::symlink("../target.json", sibling.join("settings/tasks.json")).unwrap();
    fs::write(sibling.join("target.json"), "original").unwrap();
    fs::write(f.project.join(".mcp.json"), "baseline").unwrap();
    let capture = Capture::start(
        [f.project.as_path(), sibling.as_path()],
        &f.project,
        Some(&f.project),
        Some(tempfile::tempfile_in(&f.private_temp).unwrap()),
    );
    fs::write(sibling.join("target.json"), "changed").unwrap();
    fs::write(f.project.join(".mcp.json"), "changed").unwrap();
    assert_eq!(
        capture.finish(true, Some(&f.storage)).unwrap(),
        format!(
            "{UNDO_LINE} .mcp.json.\n{UNRESTORED_LINE} {}.",
            sibling.join("target.json").display()
        )
    );
    assert_eq!(
        fs::read_to_string(sibling.join("target.json")).unwrap(),
        "changed"
    );
    assert_eq!(
        fs::read_to_string(f.project.join(".mcp.json")).unwrap(),
        "baseline"
    );
}

#[test]
fn project_control_rollback_quarantines_git_init_in_an_approved_root() {
    let mut f = Fixture::new();
    let approved = f._temp.path().join("approved");
    fs::create_dir(&approved).unwrap();
    f.extra_write_roots.push(approved.clone());

    let id = f.start(
        "set -e; git -C ../approved init --quiet --template=; mkdir -p ../approved/.git/hooks; printf fixture > ../approved/.git/hooks/pre-commit; printf keep > ../approved/ordinary",
        SandboxMode::Standard,
        false,
        Duration::from_secs(10),
    );
    let done = f.wait(&id);
    let git = approved.join(".git");
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    assert!(!git.exists(), "new .git was left in place: {done:?}");
    assert_eq!(
        done.output_preview.trim(),
        format!("{UNDO_LINE} {}.", git.display())
    );
    assert_eq!(fs::read(approved.join("ordinary")).unwrap(), b"keep");
    let saved = quarantined_entry(&f, ".git");
    assert!(saved.join("HEAD").is_file());
    assert!(saved.join("config").is_file());
    assert_eq!(
        fs::read(saved.join("hooks/pre-commit")).unwrap(),
        b"fixture"
    );
}

fn quarantined_entry(f: &Fixture, original: &str) -> PathBuf {
    let mut entries = fs::read_dir(f.storage.join("project-control-quarantine")).unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert!(entry.file_name().to_str().unwrap().starts_with(original));
    assert!(entries.next().is_none());
    entry.path()
}

fn quarantine_external_git_entry(create_entry: &str) -> (Fixture, PathBuf) {
    let mut f = Fixture::new();
    let approved = f._temp.path().join("approved");
    fs::create_dir(&approved).unwrap();
    f.extra_write_roots.push(approved.clone());

    let id = f.start(
        &format!(
            "set -e; git init --bare --quiet --template= ../approved/ordinary; {create_entry}"
        ),
        SandboxMode::Standard,
        false,
        Duration::from_secs(10),
    );
    let done = f.wait(&id);
    let git = approved.join(".git");
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    assert!(
        fs::symlink_metadata(&git).is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
        "new .git entry was left in place: {done:?}"
    );
    assert_eq!(
        done.output_preview.trim(),
        format!("{UNDO_LINE} {}.", git.display())
    );
    assert!(approved.join("ordinary/config").is_file());
    assert!(approved.join("ordinary/HEAD").is_file());
    let saved = quarantined_entry(&f, ".git");
    (f, saved)
}

#[test]
fn project_control_rollback_quarantines_external_git_symlink() {
    let (_fixture, saved) = quarantine_external_git_entry("ln -s ordinary ../approved/.git");
    assert_eq!(fs::read_link(saved).unwrap(), Path::new("ordinary"));
}

#[test]
fn project_control_rollback_quarantines_external_git_worktree_pointer() {
    let (_fixture, saved) =
        quarantine_external_git_entry("printf '%s\\n' 'gitdir: ordinary' > ../approved/.git");
    assert!(fs::symlink_metadata(&saved).unwrap().is_file());
    assert_eq!(fs::read(saved).unwrap(), b"gitdir: ordinary\n");
}

#[test]
fn project_control_rollback_replay_preserves_existing_git_and_quarantines_new_hooks() {
    let mut f = Fixture::new();
    f.registry.leave_tasks_unwatched_for_test();
    let approved = f._temp.path().join("approved");
    let git = approved.join(".git");
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    fs::write(git.join("config"), b"baseline").unwrap();
    let before = fs::metadata(&git).unwrap();
    f.extra_write_roots.push(approved);

    let id = f.start(
        "set -e; printf changed > ../approved/.git/config; mkdir ../approved/.git/hooks; printf fixture > ../approved/.git/hooks/pre-commit",
        SandboxMode::Strict,
        true,
        Duration::from_secs(30),
    );
    let paths = task_paths(&f, &id);
    until(|| super::super::persistence::read_exit_marker(&paths).unwrap());
    drop(std::mem::take(&mut f.registry));
    f.registry
        .replay_live_task_for_test(&f.storage, SESSION, &id);
    let completion = f
        .registry
        .pending_completions_for_session(SESSION)
        .into_iter()
        .find(|completion| completion.task_id == id)
        .unwrap();

    let after = fs::metadata(&git).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(
        fs::read(git.join("HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert_eq!(fs::read(git.join("config")).unwrap(), b"changed");
    assert!(!git.join("hooks").exists(), "{completion:?}");
    assert_eq!(
        fs::read(quarantined_entry(&f, "hooks").join("pre-commit")).unwrap(),
        b"fixture"
    );
    assert_eq!(
        completion.output_preview.trim(),
        format!(
            "{UNDO_LINE} {}.\n{UNRESTORED_LINE} {}.",
            git.join("hooks").display(),
            git.join("config").display()
        )
    );
}
