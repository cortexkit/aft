use super::super::{ImageKey, IMAGE_LOCK};
use super::*;
use std::fs::File;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let storage = tempfile::tempdir().unwrap();
        fs::create_dir(storage.path().join("run")).unwrap();
        Self(storage)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn source(&self, name: &str) -> (File, ImageKey) {
        let source = self.path().join(name);
        fs::write(&source, name.as_bytes()).unwrap();
        let source = File::open(source).unwrap();
        let key = ImageKey::new(&source).unwrap();
        (source, key)
    }

    fn image(&self, name: &str, legacy: bool, owner: Option<&Path>) -> PathBuf {
        let (source, key) = self.source(name);
        let image = publish(self.path(), &source, &key, owner);
        if legacy {
            fs::remove_file(image.with_file_name(TASK_LEASE)).unwrap();
        }
        image
    }

    fn task(&self, path: &str) -> PathBuf {
        let task = self.path().join(path).join(TASK_IMAGE_DIR);
        fs::create_dir_all(&task).unwrap();
        task
    }

    fn sweep(&self) -> usize {
        sweep(self.path(), Path::new(""), Path::new(""), || {
            Ok(References::Images(HashSet::new()))
        })
        .unwrap()
    }
}

fn publish(storage: &Path, source: &File, key: &ImageKey, owner: Option<&Path>) -> PathBuf {
    let image = key
        .pin_with(&storage.join("run"), source, owner, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        })
        .unwrap()
        .0;
    // A concurrent test's fork can retain the publisher's open file
    // description until exec, even though its descriptor is close-on-exec.
    // The test needs a completed publish before its nonblocking cleanup pass.
    let lock = open_image_lock(image.parent().unwrap(), false).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => panic!("the image lock stayed in use after publishing: {error}"),
        }
    }
    lock.unlock().unwrap();
    image
}

#[test]
fn pinned_executable_cleanup_removes_unreferenced_copies_once() {
    let f = Fixture::new();
    let legacy = f.image("legacy", true, None);
    let leased = f.image("leased", false, None);
    assert_eq!(f.sweep(), 2);
    for image in [legacy, leased] {
        assert!(!image.exists());
        assert!(image.with_file_name(IMAGE_LOCK).is_file());
    }
    assert_eq!(f.sweep(), 0);
}

#[test]
fn pinned_executable_cleanup_retains_task_and_daemon_leases() {
    let f = Fixture::new();
    let owner = f.path().join("run/aft-pinned-123-456");
    fs::create_dir(&owner).unwrap();
    let _owner = crate::pinned_executable::owner_lock(&owner).unwrap();
    let daemon_image = f.image("daemon", false, Some(&owner));
    let task_image = f.image("task", false, None);
    let task = f.task("pi/bash-tasks/session/bash-task/io");
    fs::hard_link(task_image.with_file_name(TASK_LEASE), task.join(TASK_LEASE)).unwrap();
    assert_eq!(f.sweep(), 0);
    assert!(daemon_image.is_file());
    assert!(task_image.is_file());
    fs::remove_dir_all(&owner).unwrap();
    fs::remove_dir_all(&task).unwrap();
    assert_eq!(f.sweep(), 2);
}

#[test]
fn pinned_executable_cleanup_retains_legacy_referenced_in_process_environments() {
    let f = Fixture::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let retained = [
        f.image("shims-env", true, None),
        f.image("path-env", true, None),
    ];
    let unused = f.image("unused", true, None);
    let environments = retained
        .iter()
        .zip(["AFT_GH_SHIMS_DIR", "PATH"])
        .map(|(image, key)| {
            let task = elsewhere.path().join(key).join(TASK_IMAGE_DIR);
            fs::create_dir_all(&task).unwrap();
            symlink(image, task.join(PROGRAM)).unwrap();
            format!("PATH=/bin\0{key}={}\0", task.join("shims").display()).into_bytes()
        });
    let count = sweep(f.path(), Path::new(""), Path::new(""), || {
        let mut images = HashSet::new();
        for env in environments {
            collect_references(&env, &mut images)?;
        }
        Ok(References::Images(images))
    })
    .unwrap();
    assert_eq!(count, 1);
    assert!(retained.iter().all(|image| image.is_file()));
    assert!(!unused.exists());
}

#[test]
fn pinned_executable_cleanup_keeps_leased_image_used_by_task_without_lease() {
    let f = Fixture::new();
    let image = f.image("leased", false, None);
    let task = f.task("task/io");
    symlink(&image, task.join(PROGRAM)).unwrap();
    assert_eq!(
        image.with_file_name(TASK_LEASE).metadata().unwrap().nlink(),
        1
    );
    let env = format!("PATH=/bin:{}\0", task.join("shims").display());
    let count = sweep(f.path(), Path::new(""), Path::new(""), || {
        let mut images = HashSet::new();
        collect_references(env.as_bytes(), &mut images)?;
        Ok(References::Images(images))
    })
    .unwrap();
    assert_eq!(count, 0);
    assert!(image.is_file());
    assert_eq!(f.sweep(), 1);
}

#[test]
fn pinned_executable_cleanup_retains_legacy_on_unresolvable_task_shims() {
    let f = Fixture::new();
    let legacy = f.image("legacy", true, None);
    let task = f.task("task/io");
    symlink(PROGRAM, task.join(PROGRAM)).unwrap();
    let env = format!("AFT_GH_SHIMS_DIR={}\0", task.join("shims").display());
    let count = sweep(f.path(), Path::new(""), Path::new(""), || {
        let mut images = HashSet::new();
        Ok(match collect_references(env.as_bytes(), &mut images) {
            Ok(()) => References::Images(images),
            Err(_) => References::Unknown,
        })
    })
    .unwrap();
    assert_eq!(count, 0);
    assert!(legacy.is_file());
}

#[test]
fn pinned_executable_cleanup_retains_legacy_on_unreadable_proc_listing() {
    let f = Fixture::new();
    let legacy = f.image("legacy", true, None);
    let result = sweep(f.path(), Path::new(""), Path::new(""), || {
        Err(io::ErrorKind::PermissionDenied.into())
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert!(legacy.is_file());
    assert_eq!(f.sweep(), 1);
}

#[test]
fn pinned_executable_cleanup_retains_legacy_for_an_older_daemon() {
    let f = Fixture::new();
    let legacy = f.image("legacy", true, None);
    let owner = f.path().join("run/aft-pinned-123-456");
    fs::create_dir(&owner).unwrap();
    let _owner = crate::pinned_executable::owner_lock(&owner).unwrap();
    assert_eq!(f.sweep(), 0);
    assert!(legacy.is_file());
}

#[test]
fn pinned_executable_cleanup_publisher_waiting_on_removal_republishes() {
    let f = Fixture::new();
    let (source, key) = f.source("deployed");
    let storage = f.path();
    let image = publish(storage, &source, &key, None);
    fs::remove_file(image.with_file_name(TASK_LEASE)).unwrap();
    let old_lock = image.with_file_name(IMAGE_LOCK).metadata().unwrap().ino();
    let (locked, begin) = std::sync::mpsc::channel();
    let (contended, finish) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let dir = image.parent().unwrap();
        let publisher = scope.spawn(move || {
            begin.recv().unwrap();
            let lock = open_image_lock(dir, false).unwrap();
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            contended.send(()).unwrap();
            publish(storage, &source, &key, None)
        });
        let Some((lock, true)) = lock_unused(&image) else {
            drop(locked);
            panic!("expected a reclaimable legacy image");
        };
        locked.send(()).unwrap();
        finish.recv().unwrap();
        assert_eq!(remove_image(&image, lock), 1);
        assert_eq!(publisher.join().unwrap(), image);
    });
    assert_eq!(fs::read(&image).unwrap(), b"deployed");
    assert_eq!(
        image.with_file_name(IMAGE_LOCK).metadata().unwrap().ino(),
        old_lock
    );
}
