//! `aft_delete` of SQLite files under the temporary directory: allowed only
//! while no process uses the requested tree. All other tools still refuse.

use super::*;
use crate::commands::delete_file::{
    handle_delete_deferred_with_restriction, handle_delete_file, install_unlink_seam_for_test,
    UnlinkStage,
};
use crate::response_finalize::DispatchOutcome;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

/// A shell that keeps `file` open, or has `folder` as its working folder,
/// until the value is dropped.
struct Holder(Child);

impl Holder {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        Self(child)
    }

    fn opens(file: &Path) -> Self {
        Self::start(
            Command::new("sh")
                .args(["-c", "exec 3<\"$1\"; echo ready; read -r _", "sh"])
                .arg(file),
        )
    }

    fn works_in(folder: &Path) -> Self {
        Self::start(
            Command::new("sh")
                .args(["-c", "echo ready; read -r _"])
                .current_dir(folder),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn database(path: &Path) {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE example (value TEXT);")
        .unwrap();
    drop(db);
    settle(path, &[]);
}

/// Wait until only this process and `holders` can have `path` open. A child that a parallel
/// test starts gets a copy of all open files of this process, and closes them
/// when its own program starts.
fn settle(path: &Path, holders: &[u32]) {
    let own = std::fs::read_link("/proc/self/exe").unwrap();
    let known: Vec<_> = holders
        .iter()
        .chain([&std::process::id()])
        .map(|pid| PathBuf::from(format!("/proc/{pid}")))
        .collect();
    let is_copy = |process: &Path| {
        !known.iter().any(|known| known == process)
            && std::fs::read_link(process.join("exe")).is_ok_and(|exe| exe == own)
            && std::fs::read_dir(process.join("fd")).is_ok_and(|list| {
                list.flatten()
                    .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|file| file == path))
            })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .any(|process| is_copy(&process.path()))
    {
        assert!(std::time::Instant::now() < deadline, "{path:?} stays open");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// A folder with a database and an ordinary file, below the temporary directory.
fn scratch(temp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let folder = temp.path().join("old-run");
    std::fs::create_dir_all(folder.join("store")).unwrap();
    std::fs::write(folder.join("log.txt"), "ordinary file").unwrap();
    let file = folder.join("store/x.db");
    database(&file);
    (folder, file)
}

/// The usual rule, which test contexts switch off: nothing under the
/// temporary directory gets a backup.
fn without_temp_backups(ctx: &AppContext) {
    ctx.backup().lock().set_temp_path_policy_for_tests(true);
}

fn delete(f: &Fixture, files: &[&Path]) -> Response {
    handle_delete_file(
        &request("delete_file", json!({"files":files,"recursive":true})),
        &f.ctx,
    )
}

fn assert_held(response: &Response, entry: &Path, pid: u32, name: &str) {
    assert!(!response.success, "{:?}", response.data);
    assert_eq!(response.data["code"], "unsafe_temp_path");
    let message = response.data["message"].as_str().unwrap();
    for part in [
        format!("'{}'", entry.display()),
        if name.is_empty() {
            format!("process {pid} has")
        } else {
            format!("process {pid} ({name})")
        },
        "Stop this program, then call aft_delete again".to_string(),
    ] {
        assert!(message.contains(&part), "{part:?} is not in {message:?}");
    }
}

#[test]
fn delete_open_database_free_folder_and_file_are_deleted() {
    let f = Fixture::new();
    without_temp_backups(&f.ctx);
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, _) = scratch(&temp);
    let response = delete(&f, &[&folder]);
    assert!(response.success, "{:?}", response.data);
    assert!(!folder.exists());
    // No undo is available here. The reply must continue to say so.
    assert!(response.data["backup_skipped_reason"].is_string());

    let file = temp.path().join("single.sqlite");
    database(&file);
    let response = handle_delete_file(&request("delete_file", json!({"file":file})), &f.ctx);
    assert!(response.success, "{:?}", response.data);
    assert!(!file.exists());
    assert!(response.data["backup_skipped_reason"].is_string());
}

#[test]
fn delete_open_database_free_tree_reuses_the_unbacked_delete_manifest() {
    use crate::commands::delete_open_files::FAIL_TREE_WALKS;
    let f = Fixture::new();
    without_temp_backups(&f.ctx);
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let folder = temp.path().join("scratch");
    std::fs::create_dir_all(folder.join("nested")).unwrap();
    std::fs::write(folder.join("nested/log.txt"), "not a database").unwrap();

    FAIL_TREE_WALKS.set(true);
    let response = handle_delete_file(
        &request("delete_file", json!({"file": folder, "recursive": true})),
        &f.ctx,
    );
    FAIL_TREE_WALKS.set(false);

    assert!(response.success, "{:?}", response.data);
    assert!(!folder.exists());
    assert!(response.data["backup_skipped_reason"].is_string());
}

#[test]
fn delete_open_database_held_by_child_is_refused_with_its_name() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let holder = Holder::opens(&file);
    for target in [&folder, &file] {
        assert_held(&delete(&f, &[target]), &file, holder.pid(), "sh");
        assert!(folder.join("log.txt").exists());
        assert!(file.exists());
    }
    drop(holder);
    let response = delete(&f, &[&folder]);
    assert!(response.success, "{:?}", response.data);
    assert!(!folder.exists());
}

/// The scan compares device and inode, so a holder that used a different
/// spelling is found, and the reply uses the spelling of the caller.
#[test]
fn delete_open_database_held_through_an_alias_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(temp.path(), &alias).unwrap();
    let requested = alias.join("old-run");
    let holder = Holder::opens(&file);
    assert_held(
        &delete(&f, &[&requested]),
        &requested.join("store/x.db"),
        holder.pid(),
        "sh",
    );
    assert!(folder.exists());
}

/// All files of the tree count, not only the database.
#[test]
fn delete_open_database_folder_with_other_open_file_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, _) = scratch(&temp);
    let log = folder.join("log.txt");
    let holder = Holder::opens(&log);
    assert_held(&delete(&f, &[&folder]), &log, holder.pid(), "sh");
    assert!(folder.exists());
}

#[test]
fn delete_open_database_folder_of_a_running_program_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let store = folder.join("store");
    let holder = Holder::works_in(&store);
    assert_held(&delete(&f, &[&folder]), &store, holder.pid(), "sh");
    assert!(file.exists());
}

fn process_name(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

/// A mapping keeps the file in use after its descriptor is closed.
#[test]
fn delete_open_database_only_mapped_is_refused() {
    use std::os::fd::AsRawFd;
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let open = std::fs::File::open(&file).unwrap();
    // SAFETY: a new read-only mapping of an open file, removed below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ,
            libc::MAP_SHARED,
            open.as_raw_fd(),
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: `map` is the mapping made above. A child of a parallel test must
    // not get a copy of it.
    assert_eq!(unsafe { libc::madvise(map, 4096, libc::MADV_DONTFORK) }, 0);
    drop(open);
    settle(&file, &[]);
    let response = delete(&f, &[&folder]);
    // SAFETY: `map` is the mapping made above and has no other user.
    assert_eq!(unsafe { libc::munmap(map, 4096) }, 0);
    assert_held(
        &response,
        &file,
        std::process::id(),
        &process_name(std::process::id()),
    );
    assert!(file.exists());
    let response = delete(&f, &[&folder]);
    assert!(response.success, "{:?}", response.data);
}

/// A process whose main thread ended while a worker thread keeps the files
/// that were open. The kernel then shows no descriptors for the process ID.
struct WorkerOnly(libc::pid_t);

impl WorkerOnly {
    fn opens(file: &Path) -> Self {
        use std::os::fd::AsRawFd;
        extern "C" fn wait_for_signal(_: *mut libc::c_void) -> *mut libc::c_void {
            loop {
                // SAFETY: pause has no preconditions.
                unsafe { libc::pause() };
            }
        }
        let open = std::fs::File::open(file).unwrap();
        let fd = open.as_raw_fd() as libc::c_uint;
        // SAFETY: the child uses only libc calls and never returns to Rust
        // code. It closes the other descriptors of the test process, so that it
        // does not hold the files of a parallel test.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::syscall(libc::SYS_close_range, 0, fd - 1, 0);
                libc::syscall(libc::SYS_close_range, fd + 1, libc::c_uint::MAX, 0);
                let mut thread = std::mem::zeroed();
                let started = libc::pthread_create(
                    &mut thread,
                    std::ptr::null(),
                    wait_for_signal,
                    std::ptr::null_mut(),
                );
                if started == 0 {
                    // `exit` as a system call ends only this thread.
                    libc::syscall(libc::SYS_exit, 0);
                }
                libc::_exit(1)
            }
        }
        let holder = Self(pid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Then the list is empty, or this kernel refuses it.
        while std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|list| list.count() > 0) {
            assert!(std::time::Instant::now() < deadline, "the main thread runs");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        holder
    }
}

impl Drop for WorkerOnly {
    fn drop(&mut self) {
        // SAFETY: the process is a child that this test did not wait for yet.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}

#[test]
fn delete_open_database_held_by_a_worker_after_the_main_thread_ended_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let holder = WorkerOnly::opens(&file);
    settle(&file, &[holder.0 as u32]);
    let name = std::fs::read_to_string(format!("/proc/{}/comm", holder.0)).unwrap();
    let response = delete(&f, &[&folder]);
    assert_held(&response, &file, holder.0 as u32, name.trim_end());
    assert!(file.exists());
    drop(holder);
    let response = delete(&f, &[&folder]);
    assert!(response.success, "{:?}", response.data);
}

/// A process that the kernel shows no descriptors of, also not to its own
/// user, such as ssh-agent. It has the lock of a connection in WAL mode.
struct Hidden(libc::pid_t);

impl Hidden {
    fn locks(shm: &Path) -> Self {
        use std::os::fd::AsRawFd;
        let open = std::fs::File::open(shm).unwrap();
        let fd = open.as_raw_fd();
        // SAFETY: the child uses only system calls and never returns to Rust
        // code. It closes the other descriptors of the test process, so that it
        // does not hold the files of a parallel test.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::syscall(libc::SYS_close_range, 0, fd as libc::c_uint - 1, 0);
                libc::syscall(
                    libc::SYS_close_range,
                    fd as libc::c_uint + 1,
                    libc::c_uint::MAX,
                    0,
                );
                let mut lock: libc::flock = std::mem::zeroed();
                lock.l_type = libc::F_RDLCK as _;
                lock.l_whence = libc::SEEK_SET as _;
                lock.l_start = 128;
                lock.l_len = 1;
                libc::prctl(libc::PR_SET_DUMPABLE, 0);
                if libc::fcntl(fd, libc::F_SETLK, &lock) != 0 {
                    libc::_exit(1);
                }
                loop {
                    libc::pause();
                }
            }
        }
        let holder = Self(pid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let locked = || {
            std::fs::read_to_string("/proc/locks")
                .unwrap()
                .lines()
                .any(|line| line.split_whitespace().any(|word| word == pid.to_string()))
        };
        while !locked() {
            assert!(
                std::time::Instant::now() < deadline,
                "the child has no lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        holder
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: the process is a child that this test did not wait for yet.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}

#[test]
fn delete_open_database_locked_by_a_process_without_visible_files_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let shm = PathBuf::from(format!("{}-shm", file.display()));
    std::fs::write(&shm, "index").unwrap();
    let holder = Hidden::locks(&shm);
    settle(&shm, &[holder.0 as u32]);
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        assert!(std::fs::read_dir(format!("/proc/{}/fd", holder.0)).is_err());
    }
    for target in [&folder, &file] {
        let pid = holder.0 as u32;
        assert_held(&delete(&f, &[target]), &shm, pid, &process_name(pid));
        assert!(file.exists());
    }
    drop(holder);
    let response = delete(&f, &[&folder]);
    assert!(response.success, "{:?}", response.data);
}

/// The AFT process gets no exception for a store that it has open itself.
#[test]
fn delete_open_database_of_this_process_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; INSERT INTO example VALUES ('live');")
        .unwrap();
    let response = delete(&f, &[&folder]);
    assert!(!response.success, "{:?}", response.data);
    let message = response.data["message"].as_str().unwrap();
    let process = format!(
        "process {} ({})",
        std::process::id(),
        process_name(std::process::id())
    );
    assert!(message.contains(&process), "{message}");
    let rows: i64 = db
        .query_row("SELECT count(*) FROM example", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

/// The database and its `-wal`, `-shm` and `-journal` files are one unit: a
/// request that names one of them is refused while another one is open.
#[test]
fn delete_open_database_with_only_a_companion_open_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let file = temp.path().join("x.db");
    database(&file);
    for suffix in ["-wal", "-shm", "-journal"] {
        let companion = temp.path().join(format!("x.db{suffix}"));
        std::fs::write(&companion, "companion").unwrap();
        let holder = Holder::opens(&companion);
        assert_held(&delete(&f, &[&file]), &companion, holder.pid(), "sh");
        drop(holder);
        let holder = Holder::opens(&file);
        assert_held(&delete(&f, &[&companion]), &file, holder.pid(), "sh");
        assert!(companion.exists());
    }
    assert!(file.exists());
}

/// SQLite follows a link at the name of the log.
#[test]
fn delete_open_database_with_a_linked_log_that_is_open_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let log = temp.path().join("live-log");
    std::fs::write(&log, "log").unwrap();
    let link = PathBuf::from(format!("{}-wal", file.display()));
    std::os::unix::fs::symlink(&log, &link).unwrap();
    let holder = Holder::opens(&log);
    for target in [&folder, &file] {
        assert_held(&delete(&f, &[target]), &log, holder.pid(), "sh");
        assert!(file.exists());
    }
    drop(holder);
    let response = delete(&f, &[&folder]);
    assert!(response.success, "{:?}", response.data);
    assert!(log.exists());
}

/// One held member stops the call before the first member is deleted.
#[test]
fn delete_open_database_in_a_batch_keeps_every_member() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let first = temp.path().join("first.txt");
    let last = temp.path().join("last.txt");
    std::fs::write(&first, "ordinary file").unwrap();
    std::fs::write(&last, "ordinary file").unwrap();
    let (folder, file) = scratch(&temp);
    let holder = Holder::opens(&file);
    let response = delete(&f, &[&first, &folder, &last]);
    assert_held(&response, &file, holder.pid(), "sh");
    assert!(first.exists() && file.exists() && last.exists());
    assert_eq!(response.data["refused_file"], json!(folder));
    assert_eq!(response.data["not_attempted"], json!([first, last]));
    assert_eq!(response.data["deleted"], json!([]));
}

/// A scan that fails gives no result for a member, so the reply names no member
/// as the refused one and lists all of them as not attempted.
#[test]
fn delete_open_database_failed_scan_refuses_no_specific_member() {
    use crate::commands::delete_open_files::FAIL_SCANS;
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let first = f.root.join("scratch.txt");
    std::fs::write(&first, "ordinary file").unwrap();
    let (folder, file) = scratch(&temp);
    FAIL_SCANS.with(|fail| fail.set(true));
    let response = delete(&f, &[&first, &folder]);
    FAIL_SCANS.with(|fail| fail.set(false));
    assert!(!response.success, "{:?}", response.data);
    assert_eq!(response.data["code"], "unsafe_temp_path");
    assert_eq!(response.data["refused_file"], Value::Null);
    assert_eq!(response.data["not_attempted"], json!([first, folder]));
    assert_eq!(response.data["deleted"], json!([]));
    assert!(first.exists() && file.exists());
}

/// The first scan is for the full batch. Each later member gets its own scan.
#[test]
fn delete_open_database_batch_scans_before_each_deletion() {
    use crate::commands::delete_open_files::SCANS;
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let files: Vec<_> = (0..20)
        .map(|index| temp.path().join(format!("{index}.db")))
        .collect();
    files.iter().for_each(|file| database(file));
    let (folder, _) = scratch(&temp);
    let mut targets: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    targets.push(&folder);
    SCANS.with(|scans| scans.set(0));
    let response = delete(&f, &targets);
    assert!(response.success, "{:?}", response.data);
    assert_eq!(response.data["deleted"].as_array().unwrap().len(), 21);
    assert_eq!(SCANS.with(std::cell::Cell::get), 21);
}

/// The scan comes after the last authorization, not at the start of the call.
#[test]
fn delete_open_database_opened_during_the_call_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    for target in [&folder, &file] {
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (started, held) = (holder.clone(), file.clone());
        let seam = install_unlink_seam_for_test(Box::new(move |stage| {
            if stage == UnlinkStage::BeforeAuthorize {
                *started.borrow_mut() = Some(Holder::opens(&held));
            }
        }));
        let response = delete(&f, &[target]);
        drop(seam);
        let pid = holder.borrow().as_ref().expect("the seam ran").pid();
        assert_held(&response, &file, pid, "sh");
        assert!(file.exists());
    }
}

/// The delete holds the folder of the file open, but the scan uses paths. A
/// replaced folder must not hide the program that uses the file.
#[test]
fn delete_open_database_in_a_replaced_folder_is_refused() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (_, file) = scratch(&temp);
    let _holder = Holder::opens(&file);
    let folder = file.parent().unwrap().to_owned();
    let moved = temp.path().join("moved");
    let (from, to) = (folder.clone(), moved.clone());
    let seam = install_unlink_seam_for_test(Box::new(move |stage| {
        if stage == UnlinkStage::BeforeUnlink {
            std::fs::rename(&from, &to).unwrap();
            std::fs::create_dir(&from).unwrap();
        }
    }));
    let response = delete(&f, &[&file]);
    drop(seam);
    assert_eq!(response.data["code"], "path_changed", "{:?}", response.data);
    assert!(moved.join("x.db").exists());
}

/// A program moves its open database, or its open WAL file, into a later member
/// after the first scan.
#[test]
fn delete_open_database_moved_into_a_later_member_is_refused() {
    for wal in [false, true] {
        let f = Fixture::new();
        let temp = tempfile::tempdir().unwrap();
        let _route = f.plugin();
        let (folder, file) = scratch(&temp);
        let first = temp.path().join("first.sqlite");
        database(&first);
        let second = temp.path().join("second.txt");
        std::fs::write(&second, "ordinary file").unwrap();
        let elsewhere = temp.path().join("live");
        let (target, moved) = if wal {
            std::fs::write(&elsewhere, "log").unwrap();
            (
                file.clone(),
                PathBuf::from(format!("{}-wal", file.display())),
            )
        } else {
            std::fs::rename(&file, &elsewhere).unwrap();
            (folder.clone(), file.clone())
        };
        let holder = Holder::opens(&elsewhere);
        let (to, deleted) = (moved.clone(), first.clone());
        let seam = install_unlink_seam_for_test(Box::new(move |stage| {
            // This is the second member: the scan of the batch is over, and the
            // last member is not listed yet.
            if stage == UnlinkStage::BeforePin && !deleted.exists() && elsewhere.exists() {
                std::fs::rename(&elsewhere, &to).unwrap();
            }
        }));
        let response = delete(&f, &[&first, &second, &target]);
        drop(seam);
        assert!(!first.exists() && !second.exists());
        assert_held(&response, &moved, holder.pid(), "sh");
        assert!(file.exists());
    }
}

/// A delete outside the project runs on a detached worker. It gets the same
/// check there, and a free database does not keep it on the request thread.
#[test]
fn delete_open_database_on_the_detached_worker() {
    let mut f = Fixture::new();
    let ctx = std::mem::replace(
        &mut f.ctx,
        crate::test_context(Box::new(crate::language::StubProvider), Config::default()),
    );
    without_temp_backups(&ctx);
    let ctx = std::sync::Arc::new(ctx);
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let run = || {
        let req = request("delete_file", json!({"files":[&folder],"recursive":true}));
        let DispatchOutcome::Deferred(mut pending) =
            handle_delete_deferred_with_restriction(&req, ctx.clone(), false)
        else {
            panic!("a delete outside the project must be detached");
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(response) = (pending.poll)(&ctx) {
                return response;
            }
            assert!(std::time::Instant::now() < deadline, "no response");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let holder = Holder::opens(&file);
    assert_held(&run(), &file, holder.pid(), "sh");
    assert!(folder.exists());
    drop(holder);
    let response = run();
    assert!(response.success, "{:?}", response.data);
    assert!(!folder.exists());
}

/// A free database does not hide the other reasons to refuse its folder.
#[test]
fn delete_open_database_keeps_the_other_refusals() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let kept = temp.path().join("kept.db");
    std::fs::hard_link(&file, &kept).unwrap();
    for target in [&folder, &file] {
        let response = delete(&f, &[target]);
        assert_eq!(response.data["code"], "unsafe_temp_path");
        assert!(
            response.data["message"]
                .as_str()
                .unwrap()
                .contains("more than one hard link"),
            "{:?}",
            response.data
        );
        assert!(file.exists());
    }
    std::fs::remove_file(&kept).unwrap();
    // The guards refuse these files with the databases, but they are none.
    let metadata = folder.join(".DS_Store");
    std::fs::write(&metadata, "view settings").unwrap();
    for target in [&folder, &metadata] {
        let response = delete(&f, &[target]);
        assert_eq!(response.data["code"], "unsafe_temp_path");
        assert!(metadata.exists());
    }
    std::fs::remove_file(&metadata).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(folder.join("socket")).unwrap();
    let response = delete(&f, &[&folder]);
    assert!(
        response.data["message"]
            .as_str()
            .unwrap()
            .contains("contains a special file"),
        "{:?}",
        response.data
    );
    assert!(file.exists());
}

/// Only the delete has the exception. The database is free in this test.
#[test]
fn delete_open_database_rule_does_not_change_other_tools() {
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let _route = f.plugin();
    let (folder, file) = scratch(&temp);
    let before = std::fs::read(&file).unwrap();
    let source = f.root.join("source.txt");
    std::fs::write(&source, "moved").unwrap();
    let target = f.root.join("target");
    let patch = format!(
        "*** Begin Patch\n*** Delete File: {}\n*** End Patch",
        file.display()
    );
    let responses = [
        crate::commands::write::handle_write(
            &request("write", json!({"file":file,"content":"x"})),
            &f.ctx,
        ),
        crate::commands::edit_match::handle_edit_match(
            &request(
                "edit_match",
                json!({"file":file,"match":"SQLite","replacement":"x"}),
            ),
            &f.ctx,
        ),
        crate::commands::move_file::handle_move_file(
            &request("move_file", json!({"file":file,"destination":target})),
            &f.ctx,
        ),
        crate::commands::move_file::handle_move_file(
            &request("move_file", json!({"file":folder,"destination":target})),
            &f.ctx,
        ),
        crate::commands::move_file::handle_move_file(
            &request("move_file", json!({"file":source,"destination":file})),
            &f.ctx,
        ),
        crate::commands::apply_patch::handle_apply_patch(
            &request("apply_patch", json!({"patch_text":patch})),
            &f.ctx,
        ),
    ];
    for (index, response) in responses.iter().enumerate() {
        assert!(!response.success, "{index}: {:?}", response.data);
        assert!(
            response.data.to_string().contains("contains a SQLite file"),
            "{index}: {:?}",
            response.data
        );
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert!(source.exists() && !target.exists());
}
