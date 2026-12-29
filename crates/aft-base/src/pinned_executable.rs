//! Process-lifetime re-exec identity, independent of the deployment pathname.
//!
//! Placement may rename a new binary over the daemon's fixed deployment pathname
//! while it serves requests. Its children must keep using the startup image.
//! Standalone hosts use versioned paths and retain normal executable discovery.

#[cfg(target_os = "macos")]
use crate::process_spawn::CommandExt as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[cfg(target_os = "macos")]
mod app_folder;
#[cfg(all(
    target_os = "macos",
    any(test, feature = "test-support", feature = "test-hooks")
))]
pub use app_folder::fixture as app_fixture;
#[cfg(target_os = "linux")]
mod linux_image;
#[cfg(all(target_os = "linux", feature = "test-hooks"))]
pub use linux_image::prepare_fixture_pin;
#[cfg(target_os = "linux")]
pub use linux_image::ImageCleanup;

#[rustfmt::skip]
test_support_visibility! {
struct PinnedExecutable {
    #[cfg(any(test, feature = "test-support"))]
    pub executable: PathBuf,
    #[cfg(not(any(test, feature = "test-support")))]
    executable: PathBuf,
    #[cfg(any(test, feature = "test-support"))]
    pub directory: PathBuf,
    #[cfg(not(any(test, feature = "test-support")))]
    directory: PathBuf,
    /// The pinned app folder, held open, when the program lies in one.
    #[cfg(target_os = "macos")]
    app: Option<app_folder::AppFolder>,
    /// Keep the daemon's reference in place while a task takes its own lease.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    leases: std::sync::RwLock<()>,
    state: Mutex<PinState>,
}
}

struct PinState {
    owner: Option<std::fs::File>,
    /// Another copy of the program, once the first can't take more links.
    #[cfg(windows)]
    spare: Option<PathBuf>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    source: std::fs::File,
    #[cfg(target_os = "linux")]
    image_key: linux_image::ImageKey,
    #[cfg(target_os = "linux")]
    pin_identity: linux_image::PinIdentity,
}

#[rustfmt::skip]
test_support_visibility! {
static PINNED: OnceLock<PinnedExecutable> = OnceLock::new();
}

thread_local! {
    static TASK_IMAGE: std::cell::RefCell<Option<TaskImage>> = const { std::cell::RefCell::new(None) };
}

/// What a task keeps of its daemon's pin, so that it can outlive the daemon.
#[derive(Clone)]
struct TaskImage {
    /// The task's own `startup-image` folder.
    directory: PathBuf,
    /// The program that the daemon starts for the task. It was resolved when
    /// the image was made, and no link that a task could change is followed
    /// again. On Linux the daemon always starts the pin itself.
    #[cfg(not(target_os = "linux"))]
    program: PathBuf,
}

const OWNER_LOCK: &str = "owner.lock";
/// An empty file beside a pin with a hard link for each task using the pin.
/// Files of the app itself must never get a second name: macOS can then take a
/// running program for the other name and find its signature broken.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const TASK_LEASE: &str = "task.lease";
/// The daemon's own second name for the program it was started from.
#[cfg(windows)]
const PIN_IMAGE: &str = "aft.exe";
pub const TASK_IMAGE_DIR: &str = "startup-image";
/// The program in the folder of a daemon or of a task, unless it lies in an
/// app folder there.
const BARE_PROGRAM: &str = if cfg!(windows) { "aft.exe" } else { "aft" };

/// The program's name in messages when it doesn't lie in an app folder.
const MODULE_NAME: &str = "ck-aft";

/// The macOS app folder that a program started through `path` belongs to, with
/// all links resolved. A policy that lets a command run the program must also
/// let it read this folder.
pub fn app_folder(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    return app_folder::enclosing(&path.canonicalize().ok()?).map(Path::to_path_buf);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

/// The name under which macOS lists this program in System Settings: the app's,
/// when it was started from an app folder, else `ck-aft`. The daemon's path is
/// the one that it resolved at its start, so a placement that replaces the
/// program meanwhile doesn't change the name.
pub fn listed_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| app_name().unwrap_or_else(|| MODULE_NAME.to_owned()))
}

#[cfg(target_os = "macos")]
fn app_name() -> Option<String> {
    let program = match SOURCE.get() {
        Some(Ok(source)) => source.path.clone(),
        _ => std::env::current_exe().ok()?.canonicalize().ok()?,
    };
    let app = app_folder::enclosing(&program)?;
    Some(app.file_stem()?.to_string_lossy().into_owned())
}

#[cfg(not(target_os = "macos"))]
fn app_name() -> Option<String> {
    None
}

/// Directories used by the initialized pin. The image may live separately
/// from the owner directory on Linux. Looking these up never initializes or
/// repairs the pin or substitutes the current executable in a standalone host.
pub fn initialized_pin_directories() -> impl Iterator<Item = &'static Path> {
    PINNED
        .get()
        .into_iter()
        .flat_map(|pin| std::iter::once(pin.directory.as_path()).chain(pin.executable.parent()))
}

#[cfg(target_os = "macos")]
struct StartupSource {
    path: PathBuf,
    file: std::fs::File,
    /// The app folder around the program, or why it can't be copied.
    app: Option<Result<app_folder::AppFolder, String>>,
}
#[cfg(target_os = "macos")]
static SOURCE: OnceLock<Result<StartupSource, String>> = OnceLock::new();

#[cfg(target_os = "macos")]
impl StartupSource {
    /// Open the program at `path` and the app folder around it. A placement
    /// can be replacing the folder just now, so a failure is tried again.
    fn open(path: &Path) -> io::Result<Self> {
        const TRIES: usize = 10;
        for _ in 1..TRIES {
            if let Ok(source) = Self::open_once(path) {
                return Ok(source);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Self::open_once(path)
    }

    fn open_once(path: &Path) -> io::Result<Self> {
        use app_folder::{AppFolder, HoldError};
        let path = path.canonicalize()?;
        let (file, app) = match AppFolder::around(&path) {
            None => (std::fs::File::open(&path)?, None),
            Some(Ok(app)) => (app.program_file().try_clone()?, Some(Ok(app))),
            Some(Err(HoldError::Unsuitable(reason))) => {
                (std::fs::File::open(&path)?, Some(Err(reason)))
            }
            Some(Err(HoldError::Changed(reason))) => return Err(io::Error::other(reason)),
        };
        Ok(Self { path, file, app })
    }
}

/// On macOS, hold the startup executable open without creating a persistent
/// pin. Metadata-only CLI modes may call this; other platforms need no handle.
pub fn capture_at_startup() {
    #[cfg(target_os = "macos")]
    SOURCE.get_or_init(|| {
        std::env::current_exe()
            .and_then(|path| StartupSource::open(&path))
            .map_err(|error| error.to_string())
    });
}

/// Called once by the daemon, before any serving-process child can be spawned.
pub fn initialize() -> io::Result<()> {
    if PINNED.get().is_some() {
        return Ok(());
    }
    let storage = crate::storage_path::storage_dir(None);
    let pin = prepare(&storage)?;
    PINNED
        .set(pin)
        .map_err(|_| io::Error::other("executable pin was initialized concurrently"))
}

#[rustfmt::skip]
test_support_visibility! {

fn prepare(storage: &Path) -> io::Result<PinnedExecutable> {
    #[cfg(target_os = "macos")]
    capture_at_startup();
    #[cfg(target_os = "macos")]
    let source = SOURCE
        .get()
        .expect("startup source captured")
        .as_ref()
        .map_err(|error| io::Error::other(error.clone()))?;
    prepare_from(
        storage,
        #[cfg(target_os = "macos")]
        source,
    )
}
}

fn prepare_from(
    storage: &Path,
    #[cfg(target_os = "macos")] source: &StartupSource,
) -> io::Result<PinnedExecutable> {
    // Resolve the image before touching storage. Keep an open source when a
    // copy is needed so a concurrent placement cannot change the copied bytes.
    #[cfg(target_os = "macos")]
    let source_file = source.file.try_clone()?;
    // Landlock shells cannot dereference an unsandboxed daemon's procfs exe
    // link. Materialize that kernel-held image once, rather than per command.
    #[cfg(target_os = "linux")]
    let source_file = std::fs::File::open(linux_image_path())?;
    #[cfg(target_os = "linux")]
    let image_key = linux_image::ImageKey::new(&source_file)?;

    crate::private_storage::open_root(storage)?;
    let storage = storage.canonicalize()?;
    let run = storage.join("run");
    match crate::private_storage::create_dir(&run) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    // Require the storage `run` path to be a directory, not a symlink.
    if !std::fs::symlink_metadata(&run)?.file_type().is_dir() {
        return Err(io::Error::other(
            "AFT storage run domain is not a directory",
        ));
    }
    crate::private_storage::tighten_open_dir(&storage, &run);
    cleanup(&run)?;
    let pid = std::process::id();
    let start = crate::process_identity::process_start_time_ms(pid)
        .ok_or_else(|| io::Error::other("cannot determine executable pin owner start time"))?;
    let directory = run.join(format!("aft-pinned-{pid}-{start}"));
    #[cfg(target_os = "linux")]
    let owner = publish_owner_directory(&directory)?;
    #[cfg(not(target_os = "linux"))]
    crate::private_storage::create_dir(&directory)?;

    let result = (|| {
        #[cfg(not(target_os = "linux"))]
        let owner = owner_lock(&directory)?;
        #[cfg(target_os = "linux")]
        let (executable, pin_identity) = image_key.pin(&run, &source_file, &directory)?;
        #[cfg(target_os = "macos")]
        let (executable, app) = {
            let (executable, app) = match &source.app {
                Some(Ok(app)) => {
                    let app = app.publish_in(&directory)?;
                    create_task_lease(&directory)?;
                    (directory.join(app.program_in_copy()), Some(app))
                }
                app => {
                    if let Some(Err(reason)) = app {
                        note(
                            log::Level::Warn,
                            format!("pinned the program without its app folder: {reason}"),
                        );
                    }
                    let destination = directory.join(BARE_PROGRAM);
                    materialize(&source.path, &source_file, &destination, link_image)?;
                    (destination, None)
                }
            };
            warm_new_image(&executable);
            (executable, app)
        };
        // Windows holds the executable image open without write/delete sharing;
        // placement cannot replace a running .exe at its deployment pathname.
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let executable = std::env::current_exe()?;
        // An update can still rename the running program and put a new one in
        // its place. The commands this daemon starts keep the old one.
        #[cfg(windows)]
        link_or_copy(&executable, &directory.join(PIN_IMAGE))?;
        std::fs::metadata(&executable)?;
        Ok(PinnedExecutable {
            executable,
            directory: directory.clone(),
            #[cfg(target_os = "macos")]
            app,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            leases: std::sync::RwLock::new(()),
            state: Mutex::new(PinState {
                owner: Some(owner),
                #[cfg(windows)]
                spare: None,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                source: source_file,
                #[cfg(target_os = "linux")]
                image_key,
                #[cfg(target_os = "linux")]
                pin_identity,
            }),
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(directory);
    }
    result
}

fn cleanup(run: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(run)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((pid, start)) = owner(&name.to_string_lossy()) else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let alive = match crate::process_identity::process_start_time_ms(pid) {
            Some(actual) => actual == start,
            // An inaccessible start time is not proof of death.
            None => crate::fs_lock::process_alive(pid),
        };
        if !alive {
            // A held lease vetoes removal, even across PID namespaces.
            let lease_path = entry.path().join(OWNER_LOCK);
            let lease = if lease_path.try_exists()? {
                let mut options = crate::private_storage::options();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW);
                }
                let Ok(file) = options.read(true).write(true).open(&lease_path) else {
                    continue;
                };
                if file.try_lock().is_err() {
                    continue;
                }
                Some(file)
            } else {
                #[cfg(target_os = "linux")]
                if crate::process_identity::probe_process(pid).0
                    != crate::process_identity::ProcessLiveness::Gone
                {
                    // A live PID's mismatching epoch may just be a clock step.
                    continue;
                }
                None
            };
            #[cfg(target_os = "macos")]
            match task_lease(&entry.path()) {
                TaskLease::InUse => {
                    note(
                        log::Level::Info,
                        format!(
                            "kept the old pin {}: a task still uses it",
                            entry.path().display()
                        ),
                    );
                    continue;
                }
                TaskLease::Free => note(
                    log::Level::Info,
                    format!("removing the old pin {}", entry.path().display()),
                ),
                TaskLease::None => {}
            }
            // Windows cannot unlink an open lock file.
            #[cfg(not(target_os = "linux"))]
            drop(lease);
            #[cfg(target_os = "linux")]
            let _lease = lease;
            match std::fs::remove_dir_all(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                // Windows keeps the file of a running program, and a command can
                // outlive its daemon. A later start removes the rest.
                Err(error) if cfg!(windows) => {
                    log::debug!("kept {}: {error}", entry.path().display())
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum TaskLease {
    /// The pin predates Linux leases or holds a bare macOS program.
    None,
    Free,
    InUse,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn task_lease(pin: &Path) -> TaskLease {
    use std::os::unix::fs::MetadataExt;
    match pin.join(TASK_LEASE).symlink_metadata() {
        Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => TaskLease::Free,
        Err(error) if error.kind() == io::ErrorKind::NotFound => TaskLease::None,
        // What can't be read is not proof that no task uses the pin.
        Ok(_) | Err(_) => TaskLease::InUse,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn create_task_lease(pin: &Path) -> io::Result<()> {
    crate::private_storage::options()
        .write(true)
        .create_new(true)
        .open(pin.join(TASK_LEASE))
        .map(drop)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn link_task_lease(
    pin: &Path,
    task: &Path,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    link(&pin.join(TASK_LEASE), &task.join(TASK_LEASE))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_linked_image(task: &Path, has_image: bool) -> io::Result<bool> {
    if has_image {
        return Ok(true);
    }
    std::fs::remove_file(task.join(TASK_LEASE))?;
    Ok(false)
}

/// The daemon pins its program before its log is open, so these lines wait
/// for [`log_startup_notes`].
#[cfg(target_os = "macos")]
static NOTES: Mutex<Vec<(log::Level, String)>> = Mutex::new(Vec::new());

#[cfg(target_os = "macos")]
fn note(level: log::Level, line: String) {
    NOTES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((level, line));
}

/// Write what the pin had to say before the log was open.
pub fn log_startup_notes() {
    #[cfg(target_os = "macos")]
    for (level, line) in std::mem::take(&mut *NOTES.lock().unwrap_or_else(|e| e.into_inner())) {
        log::log!(level, "{line}");
    }
}

fn owner_lock(directory: &Path) -> io::Result<std::fs::File> {
    let file = crate::private_storage::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(directory.join(OWNER_LOCK))?;
    file.lock_shared()?;
    Ok(file)
}

#[cfg(target_os = "linux")]
fn publish_owner_directory(directory: &Path) -> io::Result<std::fs::File> {
    let run_path = directory.parent().expect("pin owner directory in run");
    let staging = tempfile::Builder::new()
        .prefix(".pin-")
        .tempdir_in(run_path)?;
    let lease = owner_lock(staging.path())?;
    // Cleanup only recognizes published names. Make the locked directory
    // visible under its final name in one step, without replacing an owner.
    let run = crate::pinned_dir::PinnedDir::open(run_path)?;
    let source = staging
        .path()
        .file_name()
        .expect("staging directory in run");
    let target = directory.file_name().expect("pin owner directory in run");
    let entry = run.repair_entry_for_rename(source)?;
    run.repair_rename_entry_to(source, &entry, &run, target)?;
    Ok(lease)
}

impl PinnedExecutable {
    #[cfg(not(target_os = "linux"))]
    fn has_image(&self) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(app) = &self.app {
            return app.is_whole_in(&self.directory)
                && self.directory.join(TASK_LEASE).is_file()
                // No part of the path may lead out of this storage by a link.
                && self
                    .executable
                    .canonicalize()
                    .is_ok_and(|path| path == self.executable);
        }
        self.executable.is_file()
    }

    fn path(&self) -> io::Result<PathBuf> {
        self.path_observed(|_| {})
    }

    fn path_observed(&self, mut enter: impl FnMut(TaskImageStep)) -> io::Result<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            // These metadata probes can stall on filesystem I/O. A healthy
            // pin needs no mutable state and must not queue behind another
            // task's probe. The locked recheck still serializes repair.
            enter(TaskImageStep::PinCheck);
            if self.has_image() && self.directory.is_dir() {
                return Ok(self.executable.clone());
            }
        }
        enter(TaskImageStep::PinRepairWait);
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        enter(TaskImageStep::PinCheck);
        #[cfg(target_os = "linux")]
        let has_image = self
            .executable
            .symlink_metadata()
            .is_ok_and(|metadata| state.pin_identity.matches(&metadata));
        #[cfg(not(target_os = "linux"))]
        let has_image = self.has_image();
        if has_image && self.directory.is_dir() {
            return Ok(self.executable.clone());
        }
        enter(TaskImageStep::PinRepair);
        crate::slog_warn!(
            "startup executable pin missing; restoring {}",
            self.executable.display()
        );
        #[cfg(not(target_os = "linux"))]
        crate::private_storage::create_dir_all(&self.directory)?;
        #[cfg(target_os = "linux")]
        if !self.directory.try_exists()? {
            state.owner = Some(publish_owner_directory(&self.directory)?);
        }
        if !self.directory.join(OWNER_LOCK).try_exists()? {
            state.owner = Some(owner_lock(&self.directory)?);
        }
        #[cfg(target_os = "linux")]
        {
            (_, state.pin_identity) = state.image_key.pin(
                self.directory.parent().expect("pin owner directory in run"),
                &state.source,
                &self.directory,
            )?;
        }
        #[cfg(target_os = "macos")]
        if let Some(app) = &self.app {
            if !self.directory.join(TASK_LEASE).try_exists()? {
                create_task_lease(&self.directory)?;
            }
            if !app.is_whole_in(&self.directory) {
                app.restore_in(&self.directory)?;
            }
            if !self.has_image() {
                return Err(io::Error::other("the pinned app could not be restored"));
            }
        } else {
            let temporary = self.directory.join("aft.repin");
            let _ = std::fs::remove_file(&temporary);
            // The deployment pathname may now contain a different build. Only
            // the held startup image is a valid source for repair.
            materialize(&self.executable, &state.source, &temporary, |_, _| {
                Err(io::Error::other("repair from held startup image"))
            })?;
            std::fs::rename(temporary, &self.executable)?;
        }
        std::fs::metadata(&self.executable)?;
        Ok(self.executable.clone())
    }

    #[rustfmt::skip]
    test_support_visibility! {

    fn cleanup_at_exit(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let _leases = self.leases.write().unwrap_or_else(|e| e.into_inner());
        state.owner.take();
        #[cfg(target_os = "macos")]
        if matches!(task_lease(&self.directory), TaskLease::InUse) {
            // A later start removes the pin when its last task is gone.
            return;
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
    }

    fn task_image(
        &self,
        task_io: &Path,
        mut enter: impl FnMut(TaskImageStep),
    ) -> io::Result<TaskImage> {
        let executable = self.path_observed(&mut enter)?;
        enter(TaskImageStep::Retain);
        let directory = task_io.join(TASK_IMAGE_DIR);
        crate::private_storage::create_dir(&directory)?;
        let destination = directory.join(BARE_PROGRAM);
        #[cfg(all(unix, not(target_os = "linux")))]
        let program = self.place_for_task(&executable, &directory, &mut enter)?;
        #[cfg(windows)]
        let program = destination.clone();
        #[cfg(unix)]
        {
            #[cfg(target_os = "linux")]
            self.retain_linux_task(&executable, &directory, &destination)?;
            let entry = self.directory.join("shims/gh");
            let retained = directory.join("shims/gh");
            match std::fs::symlink_metadata(&entry) {
                Ok(metadata) if metadata.is_symlink() => {
                    let target = std::fs::read_link(&entry)?;
                    let target = if target == self.executable {
                        destination
                    } else {
                        target
                    };
                    crate::private_storage::create_dir(&directory.join("shims"))?;
                    std::os::unix::fs::symlink(target, &retained)?;
                }
                Ok(metadata) if metadata.is_file() => {
                    // An unverified candidate is replaced by a script that
                    // refuses to run gh. Keep that script executable in the
                    // task's PATH rather than exposing the system gh.
                    crate::private_storage::create_dir(&directory.join("shims"))?;
                    std::fs::copy(&entry, &retained)?;
                }
                Ok(_) => return Err(io::Error::other("unexpected gh shim file type")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        #[cfg(windows)]
        {
            // The task's own names for the program last as long as the task,
            // also when the daemon and its folder are gone.
            let _ = executable;
            self.place_image(&destination)?;
            self.retain_windows_entries(&directory.join("shims"))?;
        }
        Ok(TaskImage {
            directory,
            #[cfg(not(target_os = "linux"))]
            program,
        })
    }

    #[cfg(target_os = "linux")]
    fn retain_linux_task(&self, executable: &Path, task: &Path, link: &Path) -> io::Result<()> {
        let _leases = self.leases.read().unwrap_or_else(|e| e.into_inner());
        let pin = executable
            .parent()
            .expect("Linux executable in image directory");
        // A legacy pin must stay unleased: existing tasks can reference it
        // without lease links. Cleanup checks their running commands instead.
        if !matches!(task_lease(pin), TaskLease::None) {
            // Link from the daemon's reference so a completed shutdown cannot
            // hand out a lease while another daemon is clearing the image.
            match link_task_lease(&self.directory, task, |from, to| {
                std::fs::hard_link(from, to)
            }) {
                Ok(()) => {
                    if !check_linked_image(
                        task,
                        executable
                            .symlink_metadata()
                            .is_ok_and(|meta| meta.is_file()),
                    )? {
                        return Err(io::Error::other(
                            "the pinned executable disappeared while taking a lease",
                        ));
                    }
                }
                // Task storage can be on another filesystem. Keep the symlink;
                // cleanup checks whether a running command's gh path uses it.
                Err(error) => {
                    tracing::debug!(error = %error, "keeping a command's program copy without a lease");
                }
            }
        }
        std::os::unix::fs::symlink(executable, link)
    }

    /// Put the program into the task's folder and return the path from which
    /// the daemon starts it.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn place_for_task(
        &self,
        executable: &Path,
        directory: &Path,
        enter: impl FnMut(TaskImageStep),
    ) -> io::Result<PathBuf> {
        let destination = directory.join(BARE_PROGRAM);
        #[cfg(target_os = "macos")]
        if let Some(app) = &self.app {
            let program = self.lease_for_task(app, directory, enter, |from, to| {
                std::fs::hard_link(from, to)
            })?;
            std::os::unix::fs::symlink(&program, &destination)?;
            return Ok(program);
        }
        let _ = enter;
        let source = std::fs::File::open(executable)?;
        materialize(executable, &source, &destination, |from, to| {
            std::fs::hard_link(from, to)
        })?;
        Ok(destination)
    }

    /// Let the task use the pinned app where it is, and return its program.
    ///
    /// macOS assesses every new file once at its first start, which takes
    /// about two seconds for a program of this size. A copy for each task
    /// would make every command pay that. It is only the way out where a lease
    /// can't be taken, because a task must not depend on a pin that can go.
    #[cfg(target_os = "macos")]
    fn lease_for_task(
        &self,
        app: &app_folder::AppFolder,
        directory: &Path,
        mut enter: impl FnMut(TaskImageStep),
        link: impl Fn(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<PathBuf> {
        for _ in 0..3 {
            let program = self.path_observed(&mut enter)?;
            enter(TaskImageStep::Retain);
            let _leases = self.leases.read().unwrap_or_else(|e| e.into_inner());
            match link_task_lease(&self.directory, directory, &link) {
                // From here on nobody removes the pin. Somebody may have done
                // so just before, and then it is repaired once more.
                Ok(()) => {
                    if check_linked_image(directory, self.has_image())? {
                        return Ok(program);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    crate::slog_warn!("copying the pinned app for a task: no lease: {error}");
                    break;
                }
            }
        }
        app.copy_into(directory)?;
        Ok(directory.join(app.program_in_copy()))
    }

    /// Give this daemon's program another name. Without a link (another drive,
    /// or a file that has as many names as NTFS allows) the program is copied
    /// once, and later names are links to that copy.
    #[cfg(windows)]
    fn place_image(&self, destination: &Path) -> io::Result<()> {
        let image = self.directory.join(PIN_IMAGE);
        let source = if image.is_file() {
            &image
        } else {
            &self.executable
        };
        match std::fs::hard_link(source, destination) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {}
            result => return result,
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(spare) = &state.spare {
            if link_when_free(spare, destination).is_ok() {
                return Ok(());
            }
        }
        let spare = tempfile::Builder::new()
            .prefix("aft-")
            .suffix(".exe")
            .tempfile_in(&self.directory)?
            .into_temp_path()
            .keep()
            .map_err(|error| error.error)?;
        std::fs::copy(source, &spare)?;
        if link_when_free(&spare, destination).is_err() {
            link_or_copy(&spare, destination)?;
        }
        state.spare = Some(spare);
        Ok(())
    }

    /// Keep what the daemon put on the `PATH` as `gh`: its own program or a
    /// configured one, and the mark that makes it refuse.
    #[cfg(windows)]
    fn retain_windows_entries(&self, retained: &Path) -> io::Result<()> {
        use crate::file_identity::{self, FileIdentity};
        let entries = self.directory.join("shims");
        let identity = |path: &Path| match file_identity::metadata(path) {
            Ok((_, identity @ FileIdentity::Known { .. })) => Some(identity),
            _ => None,
        };
        for name in [
            crate::gh_shim_paths::WINDOWS_GH_REFUSES,
            crate::gh_shim_paths::WINDOWS_GH_EXE,
        ] {
            let entry = entries.join(name);
            if !entry.is_file() {
                continue;
            }
            if !retained.is_dir() {
                crate::private_storage::create_dir(retained)?;
            }
            let own = identity(&entry).is_some_and(|entry| {
                identity(&self.directory.join(PIN_IMAGE)) == Some(entry)
                    || identity(&self.executable) == Some(entry)
            });
            if own {
                self.place_image(&retained.join(name))?;
            } else {
                link_or_copy(&entry, &retained.join(name))?;
            }
        }
        Ok(())
    }
}

/// Link to a program that was just copied. A virus scanner opens such a file at
/// once, and Windows refuses a link for that moment.
#[cfg(windows)]
fn link_when_free(source: &Path, destination: &Path) -> io::Result<()> {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut tries = 0;
    loop {
        match std::fs::hard_link(source, destination) {
            Err(error)
                if tries < 25
                    && matches!(
                        error.raw_os_error(),
                        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                    ) =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

/// Give a program a second name, or copy it where a file can't have one. The
/// second name must be new.
pub fn link_or_copy(source: &Path, destination: &Path) -> io::Result<()> {
    match std::fs::hard_link(source, destination) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            std::fs::copy(source, destination).map(drop)
        }
        result => result,
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TaskImageStep {
    PinCheck,
    PinRepairWait,
    PinRepair,
    Retain,
}

/// Freeze the launcher and shim into the task's own artifact lifetime before
/// constructing a native profile or launching an unconfined shell. Foreground
/// tasks need the same lifetime because they can be promoted to background.
pub fn with_task_image<R>(task_io: &Path, run: impl FnOnce() -> R) -> io::Result<R> {
    with_task_image_observed(task_io, |_| {}, run)
}

#[doc(hidden)]
pub fn with_task_image_observed<R>(
    task_io: &Path,
    enter: impl FnMut(TaskImageStep),
    run: impl FnOnce() -> R,
) -> io::Result<R> {
    let Some(pin) = PINNED.get() else {
        return Ok(run());
    };
    let image = pin.task_image(task_io, enter)?;
    struct Scope(Option<TaskImage>);
    impl Drop for Scope {
        fn drop(&mut self) {
            TASK_IMAGE.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _scope = Scope(TASK_IMAGE.with(|slot| slot.replace(Some(image))));
    Ok(run())
}

pub fn task_executable(task_io: &Path) -> PathBuf {
    task_io.join(TASK_IMAGE_DIR).join(BARE_PROGRAM)
}

/// The task's own name for the program, when the daemon starts launchers from
/// another path: the pin itself. `None` when both are the same file.
pub fn task_launcher(task_io: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let from_pin = PINNED.get().is_some_and(|pin| pin.app.is_some());
    #[cfg(not(target_os = "macos"))]
    let from_pin = cfg!(target_os = "linux");
    from_pin.then(|| task_executable(task_io))
}

/// Whether a link to `target` in the `startup-image` folder `directory` is one
/// that this daemon made for the program.
#[cfg(target_os = "macos")]
pub fn is_task_program(directory: &Path, target: &Path) -> bool {
    PINNED
        .get()
        .and_then(|pin| pin.app.as_ref().map(|app| (pin, app)))
        .is_some_and(|(pin, app)| {
            target == pin.executable || target == directory.join(app.program_in_copy())
        })
}

/// The link in the task's folder that leads to the pinned app, while a launch
/// is prepared. A sandboxed command that may read the app must also be allowed
/// to follow this link. Its folder is resolved, because the sandbox compares
/// real paths, but the link itself is not.
#[cfg(target_os = "macos")]
pub fn task_program_link() -> Option<PathBuf> {
    PINNED.get()?.app.as_ref()?;
    let image = TASK_IMAGE.with(|slot| slot.borrow().clone())?;
    Some(image.directory.canonicalize().ok()?.join(BARE_PROGRAM))
}

/// What no sandboxed command may change while a launch is prepared: a changed
/// file here would be started by a later one.
#[cfg(target_os = "macos")]
pub fn launch_folders() -> Vec<PathBuf> {
    let task = TASK_IMAGE.with(|slot| slot.borrow().as_ref().map(|image| image.directory.clone()));
    PINNED
        .get()
        .map(|pin| pin.directory.clone())
        .into_iter()
        .chain(task)
        .collect()
}

/// Non-launcher plans have no launcher pathname to carry the retained image.
/// Redirect their request overrides before either the pipe or PTY adapter runs.
pub fn retain_task_environment(
    task_io: &Path,
    environment: &mut std::collections::HashMap<String, String>,
) -> io::Result<()> {
    with_task_image(task_io, || {
        let mut values = environment
            .iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        task_environment(&task_executable(task_io), &mut values);
        *environment = values
            .into_iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
    })
}

/// Whether `directory` is where some AFT process put its `gh`: in the folder of
/// a daemon or of a task.
pub fn is_image_shims_dir(directory: &Path) -> bool {
    directory.file_name() == Some(std::ffi::OsStr::new("shims"))
        && directory
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == TASK_IMAGE_DIR || owner(name).is_some())
}

pub fn is_dead_pin_path(path: &Path) -> bool {
    path.is_absolute()
        && path.ancestors().any(|ancestor| {
            ancestor
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(owner)
                .is_some()
                && ancestor.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("run"))
        })
        && matches!(path.try_exists(), Ok(false))
}

pub fn task_environment(
    launcher: &Path,
    environment: &mut std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
) {
    let Some(pin) = PINNED.get() else {
        return;
    };
    let Some(directory) = launcher
        .parent()
        .filter(|path| path.file_name() == Some(std::ffi::OsStr::new(TASK_IMAGE_DIR)))
    else {
        return;
    };
    let redirect = |path: &Path| {
        if path == pin.executable {
            return launcher.to_path_buf();
        }
        path.strip_prefix(&pin.directory)
            .map(|suffix| directory.join(suffix))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    for key in [
        crate::gh_shim_paths::GH_SHIMS_DIR_ENV,
        crate::gh_shim_paths::GH_SHIM_BINARY_ENV,
    ] {
        if let Some(value) = environment.get_mut(std::ffi::OsStr::new(key)) {
            *value = redirect(Path::new(value)).into_os_string();
        }
    }
    if let Some(value) = environment.get_mut(std::ffi::OsStr::new("PATH")) {
        let entries = std::env::split_paths(value)
            .map(|path| redirect(&path))
            .filter(|path| !is_dead_pin_path(path))
            .collect::<Vec<_>>();
        if let Ok(path) = std::env::join_paths(entries) {
            *value = path;
        }
    }
}

fn owner(name: &str) -> Option<(u32, u64)> {
    let (pid, start) = name.strip_prefix("aft-pinned-")?.split_once('-')?;
    Some((pid.parse().ok()?, start.parse().ok()?))
}

#[cfg(target_os = "macos")]
fn link_image(source: &Path, destination: &Path) -> io::Result<()> {
    // The privacy controls name the program that asks for protected
    // files (a removable volume, Documents, ...) by the path the kernel
    // reports for the responsible process's executable, and with several hard
    // links that can be any of them. Every task image then looked like a
    // different "aft", so an Allow never stuck and the prompt blocked the
    // volume until someone answered. Clone or copy the held image instead.
    let _ = (source, destination);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the daemon's executable is never hard-linked",
    ))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn materialize(
    source_path: &Path,
    source: &std::fs::File,
    destination: &Path,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // A hard link shares the install's inode. Copy group- or other-writable
    // images so another user cannot rewrite the pin through the install path.
    let linked = if source.metadata()?.mode() & 0o022 != 0 {
        Err(io::ErrorKind::PermissionDenied.into())
    } else {
        link(source_path, destination)
    };
    match linked {
        Ok(()) => {
            let held = source.metadata()?;
            let linked = std::fs::metadata(destination)?;
            if (held.dev(), held.ino()) != (linked.dev(), linked.ino()) {
                let _ = std::fs::remove_file(destination);
                return Err(io::Error::other("deployment image changed while pinning"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error),
        Err(_) => {
            // On APFS a clone of the held image is a separate file that shares
            // its blocks, so it costs no disk and keeps the signed bytes.
            #[cfg(target_os = "macos")]
            if clone_held_image(source, destination).is_ok() {
                return Ok(());
            }
            // The pin is never a link (`link_image`), and storage may be on
            // another volume. Stream the already-open image unchanged so
            // embedded code signatures on macOS remain valid.
            let mut output = crate::private_storage::executable_options()
                .write(true)
                .create_new(true)
                .open(destination)?;
            // Cloned startup handles share a cursor. Positional reads let
            // concurrent task copies and later repairs read the complete image.
            use std::io::Write;
            use std::os::unix::fs::FileExt;
            let mut offset = 0;
            let mut buffer = [0; 64 * 1024];
            loop {
                let count = match source.read_at(&mut buffer, offset) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if count == 0 {
                    break;
                }
                output.write_all(&buffer[..count])?;
                offset += count as u64;
            }
            aft_store::sync::sync_all(&output, destination)?;
            output.set_permissions(std::fs::Permissions::from_mode(0o500))?;
        }
    }
    Ok(())
}

/// Run a newly created image once, so its first launch is paid here.
///
/// On macOS the pin is a new file, not another name for the running image,
/// and the first launch of a new executable can be slow (the system assesses
/// it, and a large debug build pays for its size). The gh shim's version
/// probe allows only two seconds, so without this a slow first launch would
/// refuse the shim and leave shells without `gh`. A failure here is only
/// logged: the probe still decides whether the image is usable.
#[cfg(target_os = "macos")]
fn warm_new_image(image: &Path) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    const WARM_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
    let started = std::time::Instant::now();
    let mut child = match Command::new(image)
        .env_clear()
        .args(["gh-shim", "--shim-version"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn_locked()
    {
        Ok(child) => child,
        Err(error) => {
            log::warn!("pinned image first launch failed to start: {error}");
            return;
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < WARM_BUDGET => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => {
                // SAFETY: the child leads its own process group (spawned above).
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                log::warn!(
                    "pinned image first launch did not finish within {}s",
                    WARM_BUDGET.as_secs()
                );
                return;
            }
        }
    }
    let elapsed = started.elapsed();
    if elapsed > std::time::Duration::from_secs(1) {
        log::info!("pinned image first launch took {}ms", elapsed.as_millis());
    }
}

/// Clone the held (already open) image into `destination` as a new file, then
/// make it owner-only like every other file under AFT's storage.
#[cfg(target_os = "macos")]
fn clone_held_image(source: &std::fs::File, destination: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;
    let target =
        std::ffi::CString::new(destination.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: the descriptor is open for this call's duration and the path is
    // NUL-terminated. Cloning from the descriptor, not a path, copies the image
    // this process started from even if the deployment path was replaced.
    if unsafe { libc::fclonefileat(source.as_raw_fd(), libc::AT_FDCWD, target.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if let Err(error) =
        std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o500))
    {
        let _ = std::fs::remove_file(destination);
        return Err(error);
    }
    Ok(())
}

/// Remove this daemon's private launch directory, including exits that skip Drop.
/// Startup cleanup handles crashes and any best-effort removal failures.
pub fn cleanup_at_exit() {
    if let Some(pin) = PINNED.get() {
        pin.cleanup_at_exit();
    }
}

/// The metadata of the executable image this process started from, even
/// after another binary was renamed over its path: on Linux the image the
/// kernel holds, on macOS the file opened at startup (see
/// [`capture_at_startup`]). Elsewhere a running executable cannot be
/// replaced, so its path is read. `None` when the image cannot be examined.
pub fn startup_image_metadata() -> Option<std::fs::Metadata> {
    #[cfg(target_os = "linux")]
    {
        std::fs::metadata(linux_image_path()).ok()
    }
    #[cfg(target_os = "macos")]
    {
        capture_at_startup();
        SOURCE.get()?.as_ref().ok()?.file.metadata().ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        std::env::current_exe().and_then(std::fs::metadata).ok()
    }
}

/// Return the daemon's startup pin, or normal executable discovery for standalone
/// and library-only hosts that have not initialized a pin.
pub fn path() -> io::Result<PathBuf> {
    // On Linux the task-local path is only for the task's environment. The
    // daemon always launches the private pin, not a mutable task artifact.
    #[cfg(not(target_os = "linux"))]
    if let Some(image) = TASK_IMAGE.with(|slot| slot.borrow().clone()) {
        return Ok(image.program);
    }
    if let Some(pin) = PINNED.get() {
        return pin.path();
    }
    std::env::current_exe()
}

/// A native profile may read and execute the task's exact launcher, not its
/// containing cache. Outside launch setup there is no task grant to add.
#[cfg(target_os = "linux")]
pub fn linux_task_pin() -> io::Result<Option<PathBuf>> {
    if TASK_IMAGE.with(|slot| slot.borrow().is_some()) {
        PINNED.get().map(PinnedExecutable::path).transpose()
    } else {
        Ok(None)
    }
}

pub fn shims_dir(storage: &Path) -> PathBuf {
    if let Some(image) = TASK_IMAGE.with(|slot| slot.borrow().clone()) {
        return image.directory.join("shims");
    }
    match PINNED.get() {
        // A shared, mutable `shims/gh` could be retargeted by a second daemon
        // running a different build. Keep each server's PATH entry immutable.
        Some(pin) => pin.directory.join("shims"),
        None => storage.join(crate::gh_shim_paths::SHIMS_DIR_NAME),
    }
}

#[cfg(target_os = "linux")]
fn linux_image_path() -> PathBuf {
    // When a child shell resolves /proc/self/exe, it names the shell's image,
    // not AFT's. Use the serving PID for both the supervisor and the gh link.
    PathBuf::from(format!("/proc/{}/exe", std::process::id()))
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;

    fn release_fixture_lease(lease: std::fs::File) {
        // A parallel test can fork while the lease is open. Closing our descriptor
        // alone leaves the shared lock held until the child execs or exits.
        lease.unlock().unwrap();
    }

    #[test]
    fn pinned_executable_unpinned_path_is_current_exe() {
        assert!(PINNED.get().is_none());
        assert_eq!(path().unwrap(), std::env::current_exe().unwrap());
    }

    #[test]
    fn pinned_executable_shims_dirs_are_known_by_their_place() {
        for dir in ["/s/run/aft-pinned-7-9/shims", "/t/io/startup-image/shims"] {
            assert!(is_image_shims_dir(Path::new(dir)), "{dir}");
        }
        for dir in [
            "/scoop/shims",
            "/t/startup-image",
            "/aft-pinned-x/shims",
            "/",
        ] {
            assert!(!is_image_shims_dir(Path::new(dir)), "{dir}");
        }
    }

    #[test]
    fn pinned_executable_unpinned_shims_use_storage() {
        assert!(PINNED.get().is_none());
        let storage = tempfile::tempdir().unwrap();
        assert_eq!(
            shims_dir(storage.path()),
            storage.path().join(crate::gh_shim_paths::SHIMS_DIR_NAME)
        );
    }

    #[rustfmt::skip]
    test_support_visibility! {
    #[cfg_attr(test, test)]
    fn pinned_executable_cleanup_preserves_live_owner_and_unrelated_entries() {
        let storage = tempfile::tempdir().unwrap();
        let run = storage.path();
        let pid = std::process::id();
        let start = crate::process_identity::process_start_time_ms(pid).unwrap();
        let live = run.join(format!("aft-pinned-{pid}-{start}"));
        let reused = run.join(format!("aft-pinned-{pid}-{}", start - 1));
        let unrelated = run.join("operator-state");
        for directory in [&live, &reused, &unrelated] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("aft"), b"image").unwrap();
        }
        release_fixture_lease(owner_lock(&reused).unwrap());
        cleanup(run).unwrap();
        assert!(live.join("aft").exists());
        assert!(!reused.exists(), "a reused PID must not retain an old pin");
        assert!(unrelated.join("aft").exists());
    }
    }

    #[cfg(unix)]
    #[test]
    fn pinned_executable_cleanup_preserves_another_live_process() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let storage = tempfile::tempdir().unwrap();
        let pid = child.id();
        let start = crate::process_identity::process_start_time_ms(pid).unwrap();
        let directory = storage.path().join(format!("aft-pinned-{pid}-{start}"));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("aft"), b"live image").unwrap();
        let result = cleanup(storage.path());
        let retained = directory.join("aft").exists();
        let alive = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        result.unwrap();
        assert!(
            alive && retained,
            "cleanup removed a live process's executable"
        );
        cleanup(storage.path()).unwrap();
        assert!(!directory.exists());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn clock_step_preserves_live_executable_pin_without_exclusive_lease() {
        use crate::process_identity::{process_start_time_ms, with_linux_boot_time_for_test};
        let storage = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let start = with_linux_boot_time_for_test(100, || process_start_time_ms(pid).unwrap());
        let legacy = storage.path().join(format!("aft-pinned-{pid}-{start}"));
        std::fs::create_dir(&legacy).unwrap();
        let published = storage
            .path()
            .join(format!("aft-pinned-{pid}-{}", start - 1));
        let lease = publish_owner_directory(&published).unwrap();
        assert!(published.join(OWNER_LOCK).is_file());

        with_linux_boot_time_for_test(200, || {
            assert_ne!(process_start_time_ms(pid), Some(start));
            cleanup(storage.path()).unwrap();
            assert!(
                legacy.is_dir(),
                "a live PID with no lease needs more than a clock mismatch"
            );
            assert!(published.is_dir(), "the published lease blocks cleanup");
            release_fixture_lease(lease);
            cleanup(storage.path()).unwrap();
            assert!(legacy.is_dir());
            assert!(!published.exists(), "exclusive lease permits cleanup");
        });
    }

    #[test]
    fn pinned_executable_cleanup_lease_overrides_mismatched_process_clock() {
        let storage = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let start = crate::process_identity::process_start_time_ms(pid).unwrap();
        let directory = storage
            .path()
            .join(format!("aft-pinned-{pid}-{}", start - 1));
        std::fs::create_dir(&directory).unwrap();
        let lease = owner_lock(&directory).unwrap();
        // On Unix a duplicate shares the same flock as a forked child's descriptor.
        #[cfg(unix)]
        let inherited = lease.try_clone().unwrap();
        cleanup(storage.path()).unwrap();
        assert!(
            directory.exists(),
            "a held lease must override an apparent PID reuse"
        );
        release_fixture_lease(lease);
        cleanup(storage.path()).unwrap();
        assert!(
            !directory.exists(),
            "a released lease must not veto cleanup"
        );
        #[cfg(unix)]
        drop(inherited);
    }

    #[cfg(unix)]
    #[test]
    fn pinned_executable_task_image_and_shim_outlive_daemon_pin() {
        let storage = tempfile::tempdir().unwrap();
        let task = tempfile::tempdir().unwrap();
        let pin = prepare(storage.path()).unwrap();
        std::fs::create_dir(pin.directory.join("shims")).unwrap();
        std::os::unix::fs::symlink(&pin.executable, pin.directory.join("shims/gh")).unwrap();
        let image = pin.task_image(task.path(), |_| {}).unwrap().directory;
        pin.cleanup_at_exit();
        assert!(!pin.directory.exists());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let daemon_lease = pin
                .executable
                .with_file_name(TASK_LEASE)
                .metadata()
                .unwrap();
            let task_lease = image.join(TASK_LEASE).metadata().unwrap();
            assert_eq!(daemon_lease.nlink(), 2);
            assert_eq!(task_lease.ino(), daemon_lease.ino());
        }
        assert_eq!(
            std::fs::read_link(image.join("shims/gh")).unwrap(),
            image.join("aft")
        );
        let output = std::process::Command::new(image.join("shims/gh"))
            .args(["--list", "pinned_executable_cleanup_preserves_live_owner"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 test"));
    }

    #[cfg(windows)]
    #[test]
    fn pinned_executable_windows_gh_outlives_daemon_pin() {
        let storage = tempfile::tempdir().unwrap();
        let task = tempfile::tempdir().unwrap();
        let pin = prepare(storage.path()).unwrap();
        let shims = pin.directory.join("shims");
        std::fs::create_dir(&shims).unwrap();
        link_or_copy(&pin.executable, &shims.join("gh.exe")).unwrap();
        std::fs::write(shims.join("gh.refuses"), b"").unwrap();
        let image = pin.task_image(task.path(), |_| {}).unwrap().directory;
        pin.cleanup_at_exit();
        for program in [image.join("shims/gh.exe"), image.join("aft.exe")] {
            let output = std::process::Command::new(&program)
                .args(["--list", "pinned_executable_cleanup_preserves_live_owner"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{program:?}: {output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 test"));
        }
        assert!(image.join("shims/gh.refuses").is_file());
    }

    /// NTFS allows 1024 names for one file. A copy for each later command would
    /// fill the disk.
    #[cfg(windows)]
    #[test]
    fn pinned_executable_windows_copies_once_when_links_run_out() {
        use crate::file_identity;
        let storage = tempfile::tempdir().unwrap();
        let pin = prepare(storage.path()).unwrap();
        let links = tempfile::tempdir_in(storage.path()).unwrap();
        let image = pin.directory.join(PIN_IMAGE);
        let mut count = 0;
        while std::fs::hard_link(&image, links.path().join(count.to_string())).is_ok() {
            count += 1;
            assert!(count < 2_000);
        }
        let place = |name: &str| {
            let path = links.path().join(name);
            pin.place_image(&path).unwrap();
            file_identity::metadata(&path).unwrap().1
        };
        let first = place("first.exe");
        assert_ne!(first, file_identity::metadata(&image).unwrap().1);
        assert_eq!(place("second.exe"), first);
        pin.cleanup_at_exit();
    }

    #[cfg(unix)]
    #[test]
    fn pinned_executable_missing_pin_is_repaired_from_complete_held_image() {
        use sha2::{Digest, Sha256};
        use std::io::Seek;
        let storage = tempfile::tempdir().unwrap();
        let pin = prepare(storage.path()).unwrap();
        let digest = |path: &Path| {
            let mut hash = Sha256::new();
            io::copy(&mut std::fs::File::open(path).unwrap(), &mut hash).unwrap();
            hash.finalize()
        };
        let original = digest(&pin.executable);
        pin.state
            .lock()
            .unwrap()
            .source
            .seek(io::SeekFrom::End(0))
            .unwrap();
        std::fs::remove_dir_all(&pin.directory).unwrap();
        #[cfg(target_os = "linux")]
        std::fs::remove_file(&pin.executable).unwrap();
        assert_eq!(pin.path().unwrap(), pin.executable);
        assert_eq!(original, digest(&pin.executable));
        assert!(pin.directory.join(OWNER_LOCK).exists());
        pin.cleanup_at_exit();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pinned_executable_healthy_probe_does_not_block_another_task_image() {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::{Duration, Instant};

        let storage = tempfile::tempdir().unwrap();
        let task = tempfile::tempdir().unwrap();
        let pin = prepare(storage.path()).unwrap();
        std::thread::scope(|scope| {
            let (probing, in_probe) = channel();
            let (release, resume) = channel();
            let first = scope.spawn(|| {
                pin.path_observed(move |step| {
                    if step == TaskImageStep::PinCheck {
                        probing.send(()).unwrap();
                        resume.recv_timeout(Duration::from_secs(60)).unwrap();
                    }
                })
                .unwrap()
            });
            in_probe.recv_timeout(Duration::from_secs(30)).unwrap();

            let (completed, completion) = channel();
            let started = Instant::now();
            let pin_ref = &pin;
            let task_path = task.path();
            let second = scope.spawn(move || {
                completed
                    .send(pin_ref.task_image(task_path, |_| {}))
                    .unwrap()
            });
            // Only the first lookup is paused; the second must finish while
            // the first is still held at the healthy-pin metadata probe.
            let before_release = completion.recv_timeout(Duration::from_secs(30));
            let held_for = started.elapsed();
            release.send(()).unwrap();
            let finished_before_release = before_release.is_ok();
            let image = match before_release {
                Ok(result) => result.unwrap(),
                Err(RecvTimeoutError::Timeout) => completion.recv().unwrap().unwrap(),
                Err(error) => panic!("second task image failed: {error}"),
            };
            assert_eq!(first.join().unwrap(), pin.executable);
            second.join().unwrap();
            assert!(image.directory.join("aft").is_file());
            eprintln!(
                "second task image: finished_before_release={finished_before_release}, held_probe_ms={:.3}, total_ms={:.3}",
                held_for.as_secs_f64() * 1000.0,
                started.elapsed().as_secs_f64() * 1000.0,
            );
            assert!(
                finished_before_release,
                "a healthy pin probe queued behind another launch"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn pinned_executable_cleanup_does_not_follow_symlinks() {
        let storage = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let name = format!("aft-pinned-{}-1", std::process::id());
        let link = storage.path().join(name);
        std::fs::write(outside.path().join("aft"), b"keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        cleanup(storage.path()).unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(outside.path().join("aft")).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn pinned_executable_refuses_redirected_run_directory() {
        let storage = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), storage.path().join("run")).unwrap();
        assert!(prepare(storage.path()).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn pinned_executable_cross_volume_fallback_preserves_signed_bytes_and_executes() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let storage = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut source = std::fs::File::open(&executable).unwrap();
        let destination = storage.path().join("aft");
        materialize(&executable, &mut source, &destination, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        })
        .unwrap();
        let digest = |path: &Path| {
            let mut file = std::fs::File::open(path).unwrap();
            let mut hash = Sha256::new();
            io::copy(&mut file, &mut hash).unwrap();
            hash.finalize()
        };
        assert_eq!(digest(&executable), digest(&destination));
        let copied = std::fs::metadata(&destination).unwrap();
        assert_ne!(source.metadata().unwrap().ino(), copied.ino());
        assert_eq!(copied.permissions().mode() & 0o777, 0o500);
        let output = std::process::Command::new(&destination)
            .args(["--list", "pinned_executable_cleanup_preserves_live_owner"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 test"));
    }

    /// The daemon's own executable keeps exactly one name: its pin is a separate
    /// file, so macOS cannot report the daemon by a pin or task-image path.
    #[cfg(target_os = "macos")]
    #[test]
    fn pinned_executable_pin_is_a_separate_file_from_the_running_image() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let storage = tempfile::tempdir().unwrap();
        let executable = storage.path().join("deploy");
        std::fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        let mut source = std::fs::File::open(&executable).unwrap();
        let destination = storage.path().join("aft");
        materialize(&executable, &mut source, &destination, link_image).unwrap();
        let held = source.metadata().unwrap();
        let pinned = std::fs::metadata(&destination).unwrap();
        assert_ne!(held.ino(), pinned.ino(), "the pin is a hard link");
        assert_eq!(held.nlink(), 1, "the running image gained a second name");
        assert_eq!(pinned.permissions().mode() & 0o777, 0o500);
        assert_eq!(
            std::fs::read(&executable).unwrap(),
            std::fs::read(&destination).unwrap()
        );
        let output = std::process::Command::new(&destination)
            .args(["--list", "pinned_executable_cleanup_preserves_live_owner"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    /// Linking the running image, even once, changes its inode change time and
    /// link count. Keep the storage on the test binary's own mount so that a
    /// hard link would succeed if `prepare` or `task_image` made one.
    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_executable_prepare_and_task_image_leave_the_running_image_unchanged() {
        use std::os::unix::fs::MetadataExt;
        let image = linux_image_path();
        let beside = std::env::current_exe().unwrap();
        let beside = beside.parent().unwrap();
        let storage = tempfile::tempdir_in(beside).unwrap();
        let task = tempfile::tempdir_in(beside).unwrap();
        let before = std::fs::metadata(&image).unwrap();
        let pin = prepare(storage.path()).unwrap();
        pin.task_image(task.path(), |_| {}).unwrap();
        let pinned = std::fs::metadata(&pin.executable).unwrap();
        let after = std::fs::metadata(&image).unwrap();
        assert_ne!(
            (before.dev(), before.ino()),
            (pinned.dev(), pinned.ino()),
            "the pin is a hard link to the running image"
        );
        assert_eq!(
            before.nlink(),
            after.nlink(),
            "the running image gained a name"
        );
        assert_eq!(
            (before.ctime(), before.ctime_nsec()),
            (after.ctime(), after.ctime_nsec()),
            "the running image's inode change time moved"
        );
        pin.cleanup_at_exit();
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn pinned_executable_writable_install_gets_a_private_copy() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        for mode in [0o775, 0o757] {
            let storage = tempfile::tempdir().unwrap();
            let source_path = storage.path().join("deploy");
            let destination = storage.path().join("aft");
            std::fs::write(&source_path, b"original image").unwrap();
            std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(mode)).unwrap();
            let mut source = std::fs::File::open(&source_path).unwrap();
            materialize(&source_path, &mut source, &destination, |_, _| {
                panic!("a writable install must not be hard-linked")
            })
            .unwrap();
            let held = source.metadata().unwrap();
            let copied = destination.metadata().unwrap();
            assert_ne!((held.dev(), held.ino()), (copied.dev(), copied.ino()));
            assert_eq!(copied.permissions().mode() & 0o777, 0o500);
            assert_eq!(held.permissions().mode() & 0o777, mode);
            assert_eq!(std::fs::read(&destination).unwrap(), b"original image");
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn pinned_executable_hard_link_holds_original_inode_after_replacement() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let storage = tempfile::tempdir().unwrap();
        let source_path = storage.path().join("deploy");
        let destination = storage.path().join("aft");
        std::fs::write(&source_path, b"original image").unwrap();
        std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut source = std::fs::File::open(&source_path).unwrap();
        materialize(&source_path, &mut source, &destination, |from, to| {
            std::fs::hard_link(from, to)
        })
        .unwrap();
        assert_eq!(
            source.metadata().unwrap().ino(),
            destination.metadata().unwrap().ino()
        );
        assert_eq!(
            destination.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
        let replacement = storage.path().join("new-build");
        std::fs::write(&replacement, b"replacement image").unwrap();
        std::fs::rename(replacement, &source_path).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"original image");
        assert_eq!(std::fs::read(&source_path).unwrap(), b"replacement image");
    }
}
