//! Several accounts on one computer, and the scratch parent they once shared.
//! One test process has one user id, so a fixture reports chosen folders as
//! belonging to somebody else.

use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

struct Shared {
    dir: tempfile::TempDir,
    io: PathBuf,
}

impl Shared {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let io = dir.path().join("task-io");
        fs::create_dir(&io).unwrap();
        Self { dir, io }
    }

    fn ours(&self) -> ScratchParents {
        ScratchParents::below(self.dir.path())
    }

    /// This account, on a computer where the old shared name is taken.
    fn old_is_foreign(&self) -> ScratchParents {
        ScratchParents::for_account(self.dir.path(), self.ours().uid(), |path, metadata| {
            let foreign = path.file_name() == Some("aft-w".as_ref());
            metadata.uid().wrapping_add(u32::from(foreign))
        })
    }

    /// A computer where somebody else holds every scratch name.
    fn all_foreign(&self) -> ScratchParents {
        ScratchParents::for_account(self.dir.path(), self.ours().uid(), |_, metadata| {
            metadata.uid().wrapping_add(1)
        })
    }

    fn old(&self) -> PathBuf {
        self.dir.path().join("aft-w")
    }

    /// A task folder as an earlier version left it.
    fn old_task(&self, name: &str) -> PathBuf {
        let _ = fs::create_dir(self.old());
        fs::set_permissions(self.old(), fs::Permissions::from_mode(0o700)).unwrap();
        let task = self.old().join(name);
        fs::create_dir(&task).unwrap();
        fs::write(
            task.with_extension("owner"),
            self.io.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        task
    }
}

fn create(account: &ScratchParents, io: &Path) -> io::Result<PathBuf> {
    create_in(account, &Mutex::new(LaunchSweep::default()), io)
}

fn names(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn another_accounts_old_parent_does_not_stop_this_account() {
    let shared = Shared::new();
    let theirs = shared.old_task("000000000001");
    let account = shared.old_is_foreign();
    let before = names(&shared.old());

    let ours = create(&account, &shared.io).unwrap();
    assert_eq!(ours.parent().unwrap(), account.current());
    sweep_provider_layouts_in(&account).unwrap();
    remove_in(&account, &theirs).unwrap();
    remove_in(&account, &ours).unwrap();
    assert!(!ours.exists());
    assert_eq!(names(&shared.old()), before, "their folder was touched");

    // Even an empty one is theirs to remove.
    fs::remove_dir(&theirs).unwrap();
    fs::remove_file(theirs.with_extension("owner")).unwrap();
    create(&account, &shared.io).unwrap();
    assert!(shared.old().is_dir());
}

#[test]
fn our_old_parent_gets_nothing_new_and_goes_with_its_last_task() {
    let shared = Shared::new();
    let account = shared.ours();
    let first = shared.old_task("000000000001");
    let last = shared.old_task("000000000002");
    fs::create_dir(provider_root_in(&shared.old())).unwrap();
    let before = names(&shared.old());

    let new = create(&account, &shared.io).unwrap();
    assert_eq!(new.parent().unwrap(), account.current());
    let mut kept = before;
    kept.retain(|name| name != "env-provider");
    assert_eq!(
        names(&shared.old()),
        kept,
        "running tasks keep their folders"
    );

    remove_in(&account, &first).unwrap();
    assert!(last.is_dir(), "another task still uses the old parent");
    remove_in(&account, &last).unwrap();
    assert!(!shared.old().exists(), "the empty old parent is removed");
    remove_in(&account, &last).unwrap();
    assert!(new.is_dir());
    assert!(!shared.old().exists(), "a repeated removal recreated it");
}

#[test]
fn old_parent_is_swept_and_removed_with_its_dead_broker_records() {
    let shared = Shared::new();
    let account = shared.ours();
    let task = shared.old_task("000000000001");
    let generation = crate::gh_shim_worker_endpoints::Generation::new(&shared.old()).unwrap();
    let parent = Parent::open_for(&account.current(), &account).unwrap();
    let mut sweep = LaunchSweep::default();
    let later = SystemTime::now() + UNKNOWN_ORPHAN_AFTER * 2;
    fs::remove_dir(&shared.io).unwrap();

    sweep.run(&parent, &account, later, Instant::now()).unwrap();
    assert!(!task.exists(), "stale scratch in the old parent was kept");
    assert!(shared.old().is_dir(), "a live broker still uses the parent");

    drop(generation);
    sweep_provider_layouts_in(&account).unwrap();
    assert!(!shared.old().exists());
    sweep_provider_layouts_in(&account).unwrap();
    assert!(create(&account, dir_of(&parent)).is_ok(), "no old parent");
    assert!(!shared.old().exists());
}

fn dir_of(parent: &Parent) -> &Path {
    &parent.path
}

#[test]
fn a_taken_name_is_refused_and_the_log_names_the_folder_and_its_owner() {
    let refused = |shared: &Shared, account: &ScratchParents, needle: &str| {
        let root = account.current();
        let before = names(shared.dir.path());
        let (result, logs) = crate::logging::capture_log_lines(|| create(account, &shared.io));
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            "task temp directory must be owned by the current user with mode 0700"
        );
        let logs = logs.join("\n");
        assert!(logs.contains(&root.display().to_string()), "{logs}");
        assert!(logs.contains(needle), "{logs}");
        assert_eq!(names(shared.dir.path()), before, "no other name is tried");
    };

    let shared = Shared::new();
    let account = shared.all_foreign();
    let owner = account.uid().wrapping_add(1);
    fs::create_dir(account.current()).unwrap();
    fs::set_permissions(account.current(), fs::Permissions::from_mode(0o700)).unwrap();
    refused(&shared, &account, &format!("a folder owned by uid {owner}"));

    let shared = Shared::new();
    let account = shared.ours();
    let target = shared.dir.path().join("trap");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&target, account.current()).unwrap();
    refused(
        &shared,
        &account,
        &format!("a link owned by uid {}", account.uid()),
    );
    assert_eq!(names(&target), Vec::<String>::new());

    let shared = Shared::new();
    let account = shared.ours();
    fs::create_dir(account.current()).unwrap();
    fs::set_permissions(account.current(), fs::Permissions::from_mode(0o755)).unwrap();
    refused(&shared, &account, "with mode 0755");
}
