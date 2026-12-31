//! Direct sudo execution outside the sandbox. Password custody never passes through a shell.

#[cfg(unix)]
use std::sync::Mutex;

#[cfg(unix)]
pub fn account_is_self(account: &str) -> bool {
    use std::ffi::CString;
    let uid = unsafe { libc::getuid() };
    if let Some(number) = account.strip_prefix('#') {
        return number.parse::<libc::uid_t>().ok() == Some(uid);
    }
    let Ok(name) = CString::new(account) else {
        return false;
    };
    // getpwnam_r avoids the shared static buffer used by getpwnam/getpwuid.
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0u8; 65536];
    let status = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            pwd.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    status == 0 && !result.is_null() && unsafe { pwd.assume_init().pw_uid } == uid
}

#[cfg(unix)]
pub fn validate_account(
    command: &super::sudo_shape::SudoCommand,
) -> Result<(), super::refusal::Refusal<'_>> {
    if command.argv.get(3).map(String::as_str) == Some("-u") && account_is_self(&command.account) {
        Err(super::refusal::Refusal::SudoSelfAccount {
            account: &command.account,
        })
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn trusted_metadata(meta: &std::fs::Metadata, file: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    trusted_facts(meta.uid(), meta.mode(), meta.is_file(), meta.is_dir(), file)
}

#[cfg(unix)]
fn trusted_facts(uid: u32, mode: u32, regular: bool, directory: bool, file: bool) -> bool {
    uid == 0
        && mode & 0o022 == 0
        && if file {
            regular && mode & 0o4000 != 0
        } else {
            directory
        }
}

#[cfg(unix)]
pub fn trusted_binary() -> bool {
    verify_binary().is_ok()
}

#[cfg(unix)]
pub fn verify_binary() -> Result<(), std::path::PathBuf> {
    let path = std::path::Path::new(super::sudo_shape::SUDO_PATH);
    // Check lexical parents too: canonicalization alone could hide a writable
    // directory containing a link to a trusted system sudo.
    let check_parents = |path: &std::path::Path| {
        for parent in path.ancestors().skip(1) {
            if !std::fs::metadata(parent).is_ok_and(|meta| trusted_metadata(&meta, false)) {
                return Err(parent.to_path_buf());
            }
        }
        Ok(())
    };
    check_parents(path)?;
    let canonical = std::fs::canonicalize(path).map_err(|_| path.to_path_buf())?;
    check_parents(&canonical)?;
    std::fs::metadata(&canonical)
        .is_ok_and(|meta| trusted_metadata(&meta, true))
        .then_some(())
        .ok_or(canonical)
}

#[cfg(unix)]
mod input;
#[cfg(unix)]
mod output;
#[cfg(unix)]
mod sign;

#[cfg(unix)]
pub(crate) const SUDO_COMMAND_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Only kernel metadata, not setuid-process arguments, environment or executable.
#[derive(Clone, Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
struct Observation {
    start: u64,
    session: u32,
    real_uid: u32,
    effective_uid: u32,
    saved_uid: u32,
    name: String,
    children: bool,
    reaped_child_faults: u64,
}

#[cfg(all(test, unix))]
#[derive(Clone, Debug)]
struct LatchFailure {
    check: &'static str,
    observation: Option<Observation>,
    marker_seen: bool,
    writes: usize,
}

#[cfg(all(test, unix))]
#[derive(Clone, Debug, Default)]
struct TestDiagnostics {
    first_observation: Option<Observation>,
    first_latch_failure: Option<LatchFailure>,
    first_proc_read_error: Option<String>,
    raw_stderr_bytes: usize,
    first_marker_offset: Option<usize>,
    marker_bytes: usize,
    writes: usize,
}

#[cfg(all(test, unix))]
static TEST_DIAGNOSTICS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<u32, TestDiagnostics>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, unix))]
fn test_diagnostics(pid: u32, update: impl FnOnce(&mut TestDiagnostics)) {
    if let Some(diagnostics) = TEST_DIAGNOSTICS.get() {
        if let Some(diagnostics) = diagnostics.lock().unwrap().get_mut(&pid) {
            update(diagnostics);
        }
    }
}

#[cfg(all(test, unix))]
impl TestDiagnostics {
    fn stderr(&mut self, parser: &Marker, bytes: &[u8]) {
        self.marker_bytes = parser.bytes.len();
        if self.first_marker_offset.is_none() {
            let length = parser.pending.len() + bytes.len();
            let byte = |index: usize| {
                if index < parser.pending.len() {
                    parser.pending[index]
                } else {
                    bytes[index - parser.pending.len()]
                }
            };
            if length >= parser.bytes.len() {
                if let Some(index) = (0..=length - parser.bytes.len()).find(|index| {
                    parser
                        .bytes
                        .iter()
                        .enumerate()
                        .all(|(offset, expected)| byte(index + offset) == *expected)
                }) {
                    self.first_marker_offset =
                        Some(self.raw_stderr_bytes - parser.pending.len() + index);
                }
            }
        }
        self.raw_stderr_bytes += bytes.len();
    }

    fn raw_lengths(&self) -> (usize, usize) {
        match self.first_marker_offset {
            Some(offset) => (offset, self.raw_stderr_bytes - offset - self.marker_bytes),
            None => (self.raw_stderr_bytes, 0),
        }
    }

    fn summary(&self) -> String {
        let (before, after) = self.raw_lengths();
        let latch = self.first_latch_failure.as_ref().map(|failure| {
            format!(
                "check={} observation={:?} marker_seen={} writes={}",
                failure.check, failure.observation, failure.marker_seen, failure.writes,
            )
        });
        format!("first_observation={:?} latch={latch:?} proc_read_error={:?} raw_stderr_total={} raw_stderr_before_marker={before} raw_stderr_after_marker={after} marker_seen={}",
            self.first_observation, self.first_proc_read_error, self.raw_stderr_bytes, self.first_marker_offset.is_some())
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
trait ProcessObserver: Send + Sync {
    fn observe(&self, pid: u32) -> Option<Observation>;
    fn root_processes(&self, session: u32) -> Vec<u32>;
}

struct SystemObserver;

#[cfg(all(test, unix))]
static TEST_ROOT_OBSERVERS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<u32, std::sync::Arc<dyn ProcessObserver>>>,
> = std::sync::OnceLock::new();

pub(crate) fn root_left_running(session: u32) -> Option<super::refusal::SudoRefusal> {
    #[cfg(all(test, unix))]
    if let Some(observer) = TEST_ROOT_OBSERVERS
        .get()
        .and_then(|observers| observers.lock().ok()?.remove(&session))
    {
        return root_notice(&*observer, session);
    }
    root_notice(&SystemObserver, session)
}

fn root_notice(
    observer: &dyn ProcessObserver,
    session: u32,
) -> Option<super::refusal::SudoRefusal> {
    let pids = observer.root_processes(session);
    (!pids.is_empty()).then_some(super::refusal::SudoRefusal::RootLeftRunning { pids })
}

#[cfg(target_os = "linux")]
impl ProcessObserver for SystemObserver {
    fn observe(&self, pid: u32) -> Option<Observation> {
        let path = format!("/proc/{pid}");
        let read = |path: String| {
            let result = std::fs::read_to_string(&path);
            #[cfg(test)]
            if let Err(error) = &result {
                test_diagnostics(pid, |diagnostics| {
                    diagnostics
                        .first_proc_read_error
                        .get_or_insert_with(|| format!("{path}: {error}"));
                });
            }
            result.ok()
        };
        let stat = read(format!("{path}/stat"))?;
        let (name, fields) = stat.split_once('(')?.1.rsplit_once(") ")?;
        let fields: Vec<_> = fields.split_whitespace().collect();
        let status = read(format!("{path}/status"))?;
        let mut ids = status
            .lines()
            .find(|line| line.starts_with("Uid:"))?
            .split_whitespace()
            .skip(1);
        Some(Observation {
            start: fields.get(19)?.parse().ok()?,
            session: fields.get(3)?.parse().ok()?,
            real_uid: ids.next()?.parse().ok()?,
            effective_uid: ids.next()?.parse().ok()?,
            saved_uid: ids.next()?.parse().ok()?,
            name: name.to_owned(),
            children: !read(format!("{path}/task/{pid}/children"))?
                .trim()
                .is_empty(),
            reaped_child_faults: fields.get(8)?.parse().ok()?,
        })
    }

    fn root_processes(&self, session: u32) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut pids: Vec<_> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                self.observe(*pid)
                    .is_some_and(|p| p.session == session && p.effective_uid == 0)
            })
            .collect();
        pids.sort_unstable();
        pids
    }
}

/// `struct proc_bsdshortinfo` of `sys/proc_info.h`, which `libc` doesn't declare.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct ShortInfo {
    pid: u32,
    parent: u32,
    group: u32,
    status: u32,
    name: [u8; 16],
    flags: u32,
    uid: u32,
    gid: u32,
    real_uid: u32,
    real_gid: u32,
    saved_uid: u32,
    saved_gid: u32,
    reserved: u32,
}

/// The IDs of any process. `PROC_PIDTBSDINFO` is refused for a process of
/// another user, and sudo runs as root, so only the short record can prove it.
#[cfg(target_os = "macos")]
fn short_info(pid: i32) -> Option<ShortInfo> {
    const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
    let mut info = ShortInfo::default();
    let size = std::mem::size_of::<ShortInfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes of plain integers.
    let read =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, (&raw mut info).cast(), size) };
    (read == size).then_some(info)
}

#[cfg(target_os = "macos")]
impl ProcessObserver for SystemObserver {
    fn observe(&self, pid: u32) -> Option<Observation> {
        let process = aft_base::fs_lock::macos_kinfo(pid)?;
        let pid = i32::try_from(pid).ok()?;
        let info = short_info(pid)?;
        // The short record is readable for every user's processes, so one that
        // can't be read has ended since the list was made.
        let has_children = libproc::processes::pids_by_type(libproc::processes::ProcFilter::All)
            .ok()?
            .into_iter()
            .filter_map(|child| short_info(i32::try_from(child).ok()?))
            .any(|child| child.parent == pid as u32);
        Some(Observation {
            start: process.started_at_us?,
            session: u32::try_from(unsafe { libc::getsid(pid) }).ok()?,
            real_uid: info.real_uid,
            effective_uid: info.uid,
            saved_uid: info.saved_uid,
            name: process.comm,
            children: has_children,
            // macOS exposes no reaped-child counter to an unprivileged caller.
            // A child that appears and exits between polls cannot be observed.
            reaped_child_faults: 0,
        })
    }

    fn root_processes(&self, session: u32) -> Vec<u32> {
        let mut pids: Vec<_> =
            libproc::processes::pids_by_type(libproc::processes::ProcFilter::All)
                .unwrap_or_default()
                .into_iter()
                .filter(|pid| {
                    self.observe(*pid)
                        .is_some_and(|p| p.session == session && p.effective_uid == 0)
                })
                .collect();
        pids.sort_unstable();
        pids
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl ProcessObserver for SystemObserver {
    fn observe(&self, _: u32) -> Option<Observation> {
        None
    }
    fn root_processes(&self, _: u32) -> Vec<u32> {
        Vec::new()
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
struct Latch {
    pid: u32,
    start: Option<u64>,
    never_write: bool,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl Latch {
    fn check(&mut self, observer: &dyn ProcessObserver) -> bool {
        let observation = observer.observe(self.pid);
        #[cfg(all(test, unix))]
        let diagnostic_observation = observation.clone();
        let valid = observation.is_some_and(|p| {
            let start = *self.start.get_or_insert(p.start);
            // sudo's set_perms changes UID roles before prompting. For an
            // unprivileged observer, Linux's __ptrace_may_access requires all
            // real/effective/saved IDs to match; setuid exec also leaves sudo
            // non-dumpable. macOS denies non-root attachment to a setuid
            // process too. Holding any root ID preserves custody: a same-user
            // unprivileged process cannot acquire that ID or attach to sudo.
            let root_id_held = p.real_uid == 0 || p.effective_uid == 0 || p.saved_uid == 0;
            start == p.start
                && p.session == self.pid
                && root_id_held
                && p.name == "sudo"
                && !p.children
                && p.reaped_child_faults == 0
        });
        #[cfg(all(test, unix))]
        test_diagnostics(self.pid, |diagnostics| {
            if diagnostics.first_observation.is_none() {
                diagnostics.first_observation = diagnostic_observation.clone();
            }
            if !valid && diagnostics.first_latch_failure.is_none() {
                let check = match &diagnostic_observation {
                    None => "observation_unavailable",
                    Some(p) if self.start != Some(p.start) => "start_identity_changed",
                    Some(p) if p.session != self.pid => "session_mismatch",
                    Some(p) if p.real_uid != 0 && p.effective_uid != 0 && p.saved_uid != 0 => {
                        "no_root_uid"
                    }
                    Some(p) if p.name != "sudo" => "process_name_not_sudo",
                    Some(p) if p.children => "child_seen",
                    Some(p) if p.reaped_child_faults != 0 => "cminflt_nonzero",
                    Some(_) => "unclassified",
                };
                diagnostics.first_latch_failure = Some(LatchFailure {
                    check,
                    observation: diagnostic_observation,
                    marker_seen: diagnostics.first_marker_offset.is_some(),
                    writes: diagnostics.writes,
                });
            }
        });
        self.never_write |= !valid;
        !self.never_write
    }
}

/// Hold only the possible marker suffix. Sudo's introductory text and messages
/// from Pluggable Authentication Modules preceding the marker are discarded,
/// never sent to the task's output or saved to disk.
#[cfg_attr(not(unix), allow(dead_code))]
struct Marker {
    bytes: Vec<u8>,
    pending: Vec<u8>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl Marker {
    fn feed(&mut self, bytes: &[u8], release_available: bool) -> (usize, Vec<u8>) {
        self.pending.extend_from_slice(bytes);
        let mut count = 0;
        let mut output = Vec::new();
        while let Some(index) = self
            .pending
            .windows(self.bytes.len())
            .position(|w| w == self.bytes)
        {
            count += 1;
            self.pending.drain(..index + self.bytes.len());
        }
        // Output filtering starts only after the caller has handled the first
        // marker. Keeping the final marker-length suffix also hides split retries.
        if release_available {
            let keep = (1..self.bytes.len().min(self.pending.len() + 1))
                .rev()
                .find(|&n| self.pending.ends_with(&self.bytes[..n]))
                .unwrap_or(0);
            output.extend(self.pending.drain(..self.pending.len() - keep));
        } else if self.pending.len() >= self.bytes.len() {
            let end = self.pending.len() - self.bytes.len() + 1;
            output.extend(self.pending.drain(..end));
        }
        (count, output)
    }
}

#[cfg(unix)]
mod execution {
    use super::*;
    use crate::local_secret::approval::{Approved, Result};
    use crate::local_secret::card_log::{CardEnd, CardLog};
    use crate::local_secret::refusal::{NothingGiven, Program, Refusal};
    use crate::secret::vault::Material;
    use std::cell::RefCell;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::task::Poll;
    use std::time::{Duration, Instant};

    fn nothing(reason: NothingGiven) -> Refusal<'static> {
        Refusal::nothing(Program::Sudo, reason)
    }

    struct Capture {
        done: AtomicBool,
        drain_deadline: OnceLock<Instant>,
        stop_delivery: tokio::sync::Notify,
        refusal: Mutex<Option<super::super::refusal::SudoRefusal>>,
        stalled_input: Mutex<Option<File>>,
        input_accounting: Option<Arc<super::input::Accounting>>,
        forwarding: Option<Arc<output::Forwarding>>,
    }

    impl Capture {
        fn draining(&self) -> bool {
            self.drain_deadline.get().is_some()
        }

        fn request_drain(&self) -> Instant {
            let deadline = Instant::now() + crate::bash_background::process::TERMINATE_GRACE;
            if self.drain_deadline.set(deadline).is_ok() {
                self.stop_delivery.notify_one();
            }
            *self.drain_deadline.get().expect("drain requested")
        }
    }
    static CAPTURES: OnceLock<Mutex<std::collections::HashMap<u32, Arc<Capture>>>> =
        OnceLock::new();
    #[cfg(test)]
    static WRITES: OnceLock<
        Mutex<std::collections::HashMap<u32, Arc<std::sync::atomic::AtomicUsize>>>,
    > = OnceLock::new();

    #[cfg(test)]
    pub(super) fn take_writes(pid: u32) -> usize {
        WRITES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&pid)
            .unwrap()
            .load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn take_diagnostics(pid: u32) -> TestDiagnostics {
        TEST_DIAGNOSTICS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&pid)
            .unwrap()
    }

    pub(crate) fn poll_capture_drain(pid: u32) -> Poll<Option<super::super::refusal::SudoRefusal>> {
        let Some(captures) = CAPTURES.get() else {
            return Poll::Ready(None);
        };
        let mut captures = captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(capture) = captures.get(&pid) else {
            return Poll::Ready(None);
        };
        let done = capture.done.load(Ordering::Acquire);
        if (!done
            || capture
                .forwarding
                .as_ref()
                .is_some_and(|relay| !relay.done()))
            && Instant::now() < capture.request_drain()
        {
            return Poll::Pending;
        }
        let capture = captures.remove(&pid).expect("capture is registered");
        drop(captures);
        if let Some(input) = &capture.input_accounting {
            input.finish();
        }
        // A monitor delayed by I/O cannot hold up the exit or stop reply.
        if !done {
            return Poll::Ready(None);
        }
        let refusal = capture
            .refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Poll::Ready(refusal)
    }

    pub(crate) fn finish_capture(pid: u32) -> Option<super::super::refusal::SudoRefusal> {
        loop {
            match poll_capture_drain(pid) {
                Poll::Ready(refusal) => return refusal,
                Poll::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn take_stalled_input(pid: u32) -> Option<File> {
        let capture = CAPTURES.get()?.lock().ok()?.get(&pid)?.clone();
        let pipe = capture.stalled_input.lock().ok()?.take();
        pipe
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn finish_door_input(pid: u32) -> bool {
        let accounting = CAPTURES
            .get()
            .and_then(|captures| captures.lock().ok()?.get(&pid)?.input_accounting.clone());
        accounting.is_some_and(|input| input.finish())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn stop_door_input(pid: u32) {
        if let Some(capture) = CAPTURES
            .get()
            .and_then(|captures| captures.lock().ok()?.get(&pid).cloned())
        {
            let deadline = capture.request_drain();
            if let Some(relay) = &capture.forwarding {
                relay.stop_at(deadline);
            }
        }
    }

    fn runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("sudo runtime")
        })
    }

    pub fn run_async<F: std::future::Future>(future: F) -> F::Output {
        let runtime = runtime();
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| runtime.block_on(future))
        } else {
            runtime.block_on(future)
        }
    }

    /// Wait for the person on the sudo runtime, so that neither the caller's
    /// thread nor its runtime is held while they decide. Dropping the returned
    /// wait ends it, and with it the card and everything the card released.
    pub fn wait_for_person<T: Send + 'static>(
        future: impl std::future::Future<Output = T> + Send + 'static,
    ) -> PersonWait<T> {
        PersonWait(Some(runtime().spawn(future)))
    }

    pub struct PersonWait<T>(Option<tokio::task::JoinHandle<T>>);

    impl<T> std::future::Future for PersonWait<T> {
        type Output = std::result::Result<T, tokio::task::JoinError>;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<Self::Output> {
            let task = self.0.as_mut().expect("only dropping takes the task");
            std::pin::Pin::new(task).poll(cx)
        }
    }

    impl<T> Drop for PersonWait<T> {
        fn drop(&mut self) {
            if let Some(task) = self.0.take() {
                task.abort();
                // An answer that came just before the abort is dropped here.
                discard(task);
            }
        }
    }

    /// Drop approved material that will not be used. Dropping it withdraws its
    /// card, which needs a runtime; the threads that start commands have none.
    pub fn discard<T>(unused: T) {
        let _runtime = runtime().enter();
        drop(unused);
    }

    pub struct Handoff {
        pub argv: Vec<String>,
        pub approved: Approved<Material>,
        pub registry: crate::bash_background::BgTaskRegistry,
        pub session: String,
        // Mask lifetime is the agent's authorization scope, not the ephemeral
        // program: detached output may still contain the password afterwards.
        pub mask_scope: subc_protocol::scope::ScopeStamp,
    }

    pub(crate) struct StartIo<'a> {
        pub workdir: &'a Path,
        pub session_dir: &'a Path,
        pub directory: Option<File>,
        pub stdin: Option<File>,
        pub stdout: File,
        pub stderr: File,
        pub give_way: bool,
    }

    thread_local! { static HANDOFF: RefCell<Option<Handoff>> = const { RefCell::new(None) }; }
    thread_local! { static SPAWN_REFUSAL: RefCell<Option<Refusal<'static>>> = const { RefCell::new(None) }; }

    pub(crate) fn record_spawn_refusal(refusal: Refusal<'static>) {
        SPAWN_REFUSAL.with(|slot| *slot.borrow_mut() = Some(refusal));
    }

    #[cfg(test)]
    thread_local! { static TEST_PROCESS: RefCell<Option<(std::path::PathBuf, Arc<dyn ProcessObserver>)>> = const { RefCell::new(None) }; }

    #[cfg(test)]
    pub(super) fn with_test_process<R>(
        executable: std::path::PathBuf,
        observer: Arc<dyn ProcessObserver>,
        run: impl FnOnce() -> R,
    ) -> R {
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                TEST_PROCESS.with(|slot| drop(slot.borrow_mut().take()));
            }
        }
        TEST_PROCESS.with(|slot| *slot.borrow_mut() = Some((executable, observer)));
        let _cleanup = Cleanup;
        run()
    }

    pub(crate) fn pending() -> bool {
        HANDOFF.with(|slot| slot.borrow().is_some())
    }

    /// The approval came before the task, so its log entry learns the task here.
    pub(crate) fn name_task(task_id: &str) {
        HANDOFF.with(|slot| {
            if let Some(handoff) = slot.borrow().as_ref() {
                handoff.approved.card_log().set_task(task_id);
            }
        });
    }

    pub fn with_handoff<R>(handoff: Handoff, launch: impl FnOnce() -> R) -> Result<R> {
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                HANDOFF.with(|slot| discard(slot.borrow_mut().take()));
            }
        }
        let log = handoff.approved.card_log();
        let not_started = || Err(log.refuse(nothing(NothingGiven::SudoNotStarted)));
        if pending() {
            return not_started();
        }
        HANDOFF.with(|slot| *slot.borrow_mut() = Some(handoff));
        SPAWN_REFUSAL.with(|slot| *slot.borrow_mut() = None);
        let _cleanup = Cleanup;
        let result = launch();
        if let Some(refusal) = SPAWN_REFUSAL.with(|slot| slot.borrow_mut().take()) {
            return Err(refusal);
        }
        if pending() {
            return not_started();
        }
        Ok(result)
    }

    pub(crate) fn spawn(
        command: &str,
        workdir: &Path,
        session_dir: &Path,
        stdout: File,
        stderr_output: File,
        give_way: bool,
    ) -> Result<Option<crate::posix_spawn::Child>> {
        let Some(handoff) = HANDOFF.with(|slot| slot.borrow_mut().take()) else {
            return Ok(None);
        };
        let log = handoff.approved.card_log();
        if crate::local_secret::statement::quote_argv(&handoff.argv)? != command {
            discard(handoff);
            return Err(log.refuse(nothing(NothingGiven::SudoNotStarted)));
        }
        start(
            handoff,
            StartIo {
                workdir,
                session_dir,
                directory: None,
                stdin: None,
                stdout,
                stderr: stderr_output,
                give_way,
            },
        )
        .map(Some)
    }

    pub(crate) fn start(handoff: Handoff, io: StartIo<'_>) -> Result<crate::posix_spawn::Child> {
        start_with(handoff, io, || Ok(()))
    }

    pub(crate) fn start_with(
        handoff: Handoff,
        io: StartIo<'_>,
        before_spawn: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<crate::posix_spawn::Child> {
        let log = handoff.approved.card_log();
        // If a start fails, dropping the approval may still withdraw its card.
        let _runtime = runtime().enter();
        start_inner(handoff, io, None, before_spawn).map_err(|refusal| log.refuse(refusal))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn start_at_door(
        handoff: Handoff,
        io: StartIo<'_>,
        task_id: &str,
        before_spawn: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<crate::posix_spawn::Child> {
        let log = handoff.approved.card_log();
        let _runtime = runtime().enter();
        start_inner(handoff, io, Some(task_id), before_spawn).map_err(|refusal| log.refuse(refusal))
    }

    fn start_inner(
        mut handoff: Handoff,
        io: StartIo<'_>,
        door_task_id: Option<&str>,
        before_spawn: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<crate::posix_spawn::Child> {
        use std::os::fd::{AsRawFd, OwnedFd};
        if handoff.argv.first().map(String::as_str)
            != Some(crate::local_secret::sudo_shape::SUDO_PATH)
        {
            return Err(nothing(NothingGiven::SudoNotStarted));
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| nothing(NothingGiven::SudoNotStarted))?;
        let marker = format!("{:032x}", u128::from_le_bytes(random));
        let executable = std::path::PathBuf::from(&handoff.argv[0]);
        let observer: Arc<dyn ProcessObserver> = Arc::new(SystemObserver);
        #[cfg(test)]
        let (executable, observer) = TEST_PROCESS
            .with(|slot| slot.borrow().clone())
            .unwrap_or((executable, observer));
        #[cfg(any(test, feature = "test-support"))]
        let (executable, observer) =
            match crate::local_secret::sudo_approval::test_support::executable(&handoff.session) {
                Some(executable) => (
                    executable,
                    Arc::new(super::RootSudoForTest) as Arc<dyn ProcessObserver>,
                ),
                None => (executable, observer),
            };
        let (stdout, stderr, door, direct) = if let Some(task_id) = door_task_id {
            let failed = || nothing(NothingGiven::SudoNotStarted);
            let sink = || {
                handoff
                    .registry
                    .local_secret_output_sink(&handoff.session, task_id)
                    .filter(|sink| !sink.ended())
                    .ok_or_else(failed)
            };
            let output::Prepared {
                stdout,
                stderr,
                error,
                relay,
                forwarding,
            } = output::Prepared::new(io.stdout, io.stderr, sink()?, sink()?)
                .map_err(|_| failed())?;
            (
                stdout,
                Stdio::from(stderr),
                Some((error, relay, forwarding)),
                None,
            )
        } else {
            (io.stdout, Stdio::piped(), None, Some(io.stderr))
        };
        let mut cmd = Command::new(executable);
        cmd.args(&handoff.argv[1..])
            .env_clear()
            .env("PATH", SUDO_COMMAND_PATH)
            .env("LC_ALL", "C")
            .env("SUDO_PROMPT", &marker)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(stderr);
        if io.directory.is_none() {
            cmd.current_dir(io.workdir);
        }
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(move || {
                if let Some(directory) = &io.directory {
                    if libc::fchdir(directory.as_raw_fd()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Lowered before sudo starts: once it runs as root, AFT may no longer
        // change its priority.
        crate::privacy_spawn::install_for_command(&mut cmd, false, io.give_way, true)
            .map_err(|_| nothing(NothingGiven::SudoNotStarted))?;
        let command_input = io
            .stdin
            .map(|source| {
                let mut args = handoff.argv.iter();
                let command = args
                    .find(|arg| *arg == "--")
                    .and_then(|_| args.next())
                    .ok_or(nothing(NothingGiven::SudoNotStarted))?;
                Ok::<_, Refusal<'static>>((
                    source,
                    sign::CommandNames::for_command(command, io.workdir, &handoff.session),
                ))
            })
            .transpose()?;
        let mut door_pipe = None;
        let mut child = run_async(handoff.approved.spawn_sudo(|| {
            // Includes std's creation of stdin/stderr pipes, not merely fork.
            crate::process_spawn::with_spawn_lock(|held| {
                if command_input.is_some() {
                    // Retain a close-on-exec read descriptor for backlog
                    // accounting, not for reading passwords or input.
                    let (reader, writer) = std::io::pipe()?;
                    door_pipe = Some((File::from(OwnedFd::from(writer)), reader.try_clone()?));
                    cmd.stdin(Stdio::from(reader));
                }
                before_spawn()?;
                held.spawn(&mut cmd)
            })
        }))?
        .map_err(|_| nothing(NothingGiven::SudoNotStarted))?;
        drop(cmd);
        let started = Instant::now();
        let pid = child.id();
        #[cfg(test)]
        TEST_DIAGNOSTICS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap()
            .insert(pid, TestDiagnostics::default());
        #[cfg(test)]
        let writes = {
            let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            WRITES
                .get_or_init(Mutex::default)
                .lock()
                .unwrap()
                .insert(pid, writes.clone());
            writes
        };
        let (input, command_input) = match command_input.zip(door_pipe) {
            Some(((source, names), (input, reader))) => (
                input,
                Some(super::input::Input::new(
                    source,
                    sign::Sign::new(pid, names),
                    reader,
                )),
            ),
            None => (
                child
                    .stdin
                    .take()
                    .map(OwnedFd::from)
                    .map(File::from)
                    .ok_or(nothing(NothingGiven::HandoffFailed))?,
                None,
            ),
        };
        let (error, relay, forwarding) = if let Some((error, relay, forwarding)) = door {
            (error, Some(relay), Some(forwarding))
        } else {
            let error = child
                .stderr
                .take()
                .ok_or(nothing(NothingGiven::HandoffFailed))?;
            (File::from(OwnedFd::from(error)), None, None)
        };
        let mut initial_latch = Latch {
            pid,
            start: None,
            never_write: false,
        };
        initial_latch.check(&*observer);
        let latch = Arc::new(Mutex::new(initial_latch));
        let capture = Arc::new(Capture {
            done: AtomicBool::new(false),
            drain_deadline: OnceLock::new(),
            stop_delivery: tokio::sync::Notify::new(),
            refusal: Mutex::new(None),
            stalled_input: Mutex::new(None),
            input_accounting: command_input.as_ref().map(super::input::Input::accounting),
            forwarding,
        });
        CAPTURES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid, capture.clone());
        let watch_latch = latch.clone();
        let watch_capture = capture.clone();
        let watch_observer = observer.clone();
        std::thread::spawn(move || {
            while !watch_capture.done.load(Ordering::Acquire) && !watch_capture.draining() {
                watch_latch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .check(&*watch_observer);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let log = handoff.approved.card_log();
        #[cfg(test)]
        let follow_capture = crate::logging::capture_follower();
        let session_dir = io.session_dir.to_owned();
        std::thread::spawn(move || {
            #[cfg(test)]
            follow_capture();
            let refusal = monitor(
                handoff,
                &session_dir,
                marker,
                input,
                error,
                direct,
                relay,
                command_input,
                started,
                latch,
                &capture,
                &*observer,
                &log,
                #[cfg(test)]
                writes,
            )
            .map(|refusal| log.refuse(refusal));
            *capture
                .refusal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                refusal.map(super::super::refusal::SudoRefusal::from_refusal);
            capture.done.store(true, Ordering::Release);
        });
        // Only the monitor owns stdin; no other task-startup code can write it.
        Ok(child.into())
    }

    fn monitor(
        handoff: Handoff,
        session_dir: &Path,
        marker: String,
        input: File,
        error: File,
        mut output: Option<File>,
        mut relay_output: Option<output::Stderr>,
        mut command_input: Option<super::input::Input>,
        started: Instant,
        latch: Arc<Mutex<Latch>>,
        capture: &Capture,
        observer: &dyn ProcessObserver,
        log: &CardLog,
        #[cfg(test)] writes: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Option<Refusal<'static>> {
        use std::os::fd::AsRawFd;
        let fd = error.as_raw_fd();
        let door = capture.forwarding.as_deref();
        if door.is_none() && unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Some(nothing(NothingGiven::HandoffFailed));
        }
        let mut error = Some(error);
        let mut registry = Some(handoff.registry);
        let mut approved = Some(handoff.approved);
        let mut input = Some(input);
        let mut parser = Marker {
            bytes: marker.as_bytes().to_vec(),
            pending: Vec::new(),
        };
        let mut prompted = false;
        let mut asked = false;
        let mut before = Vec::new();
        let mut password_written = None;
        let mut stderr_eof = false;
        let mut seen = false;
        let mut chunk = [0u8; 4096];
        let mut failure = None;
        loop {
            let draining_door = door.is_some() && capture.draining();
            if door.is_some_and(output::Forwarding::stopped)
                || (door.is_none()
                    && capture
                        .drain_deadline
                        .get()
                        .is_some_and(|deadline| Instant::now() >= *deadline))
            {
                break;
            }
            if draining_door {
                // The direct child was reaped (or Stop was requested). Only
                // the pipe may outlive that start; stop inspecting its PID.
                drop(registry.take());
                drop(command_input.take());
            }
            let safe = !draining_door
                && latch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .check(observer);
            if !safe || capture.draining() {
                drop(approved.take());
                if command_input.is_none() || capture.draining() {
                    drop(input.take());
                }
            }
            if let Some(relay) = command_input.as_mut().filter(|_| !capture.draining()) {
                seen |= relay.saw_command();
                if relay.sample(seen).is_err() {
                    failure = Some(nothing(NothingGiven::HandoffFailed));
                    break;
                }
            }
            if let Some(door) = door.filter(|_| approved.is_none() || seen) {
                door.ready();
            }
            if relay_output.as_ref().is_some_and(output::Stderr::closed) {
                // Closing the read end, not just discarding bytes, propagates
                // a closed client stderr to the program that is writing it.
                drop(error.take());
                stderr_eof = true;
            }
            let stderr = if !relay_output.as_mut().is_none_or(output::Stderr::ready) {
                Err(std::io::ErrorKind::WouldBlock.into())
            } else if stderr_eof {
                if draining_door {
                    Ok(0)
                } else {
                    Err(std::io::ErrorKind::WouldBlock.into())
                }
            } else {
                error.as_mut().expect("stderr is open").read(&mut chunk)
            };
            match stderr {
                Ok(0) if command_input.is_none() || capture.draining() => break,
                Ok(0) => stderr_eof = true,
                Ok(n) => {
                    #[cfg(test)]
                    test_diagnostics(latch.lock().unwrap().pid, |diagnostics| {
                        diagnostics.stderr(&parser, &chunk[..n])
                    });
                    if !prompted {
                        before.extend_from_slice(&chunk[..n]);
                        if before
                            .windows(b"must have a tty".len())
                            .any(|w| w == b"must have a tty")
                            || before
                                .windows(b"terminal is required".len())
                                .any(|w| w == b"terminal is required")
                        {
                            failure = Some(Refusal::SudoRequiresTerminal);
                            break;
                        }
                        if before.len() > 4096 {
                            before.drain(..before.len() - 4096);
                        }
                    }
                    let (markers, tail) = parser.feed(&chunk[..n], door.is_some());
                    asked |= markers > 0;
                    if markers > 0 && (prompted || !capture.draining()) && !seen {
                        if prompted || markers > 1 {
                            failure = Some(Refusal::SudoPasswordRejected);
                            break;
                        }
                        prompted = true;
                        before.clear();
                        let Some(approval) = approved.take() else {
                            // Only a failed process check takes the approval away
                            // before the first prompt.
                            failure = Some(nothing(NothingGiven::SudoUnverified));
                            break;
                        };
                        let delivery = approval.deliver(|password| {
                            crate::local_secret::approval::validate_sudo_password(&password)
                                .map_err(|error| log.refused(CardEnd::TypedTextUnusable, error))?;
                            // Recheck immediately before hand-off as well as in
                            // the continuous watcher (which stays live in fetch).
                            if !latch
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .check(observer)
                            {
                                return Err(nothing(NothingGiven::SudoUnverified));
                            }
                            if !password.is_empty() {
                                registry
                                    .as_ref()
                                    .expect("mask registration precedes drain")
                                    .register_local_secret_mask_in(
                                        &handoff.session,
                                        &handoff.mask_scope,
                                        &marker,
                                        password.expose(),
                                        Some(session_dir),
                                    )?;
                            }
                            if capture.draining() {
                                return Err(log.refused(
                                    CardEnd::CommandEnded,
                                    nothing(NothingGiven::HandoffFailed),
                                ));
                            }
                            if let Some(door) = door {
                                door.ready();
                            }
                            let failed = nothing(NothingGiven::HandoffFailed);
                            let mut pipe = input.take().ok_or(failed)?;
                            pipe.write_all(password.expose())
                                .and_then(|()| pipe.write_all(b"\n"))
                                .map_err(|_| failed)?;
                            password_written = Some(Instant::now());
                            log.delivered();
                            #[cfg(test)]
                            writes.fetch_add(1, Ordering::Release);
                            #[cfg(test)]
                            test_diagnostics(latch.lock().unwrap().pid, |diagnostics| {
                                diagnostics.writes += 1
                            });
                            if command_input.is_some() {
                                input = Some(pipe);
                            }
                            drop(password);
                            Ok(())
                        });
                        match run_async(async {
                            tokio::select! {
                                biased;
                                _ = capture.stop_delivery.notified() => None,
                                result = delivery => Some(result),
                            }
                        }) {
                            Some(Ok(Ok(()))) => {}
                            None => break,
                            Some(Ok(Err(e)) | Err(e)) => {
                                if capture.draining() {
                                    break;
                                }
                                failure = Some(e);
                                break;
                            }
                        }
                    }
                    if prompted || !safe || seen {
                        if let Some(relay) = &mut relay_output {
                            relay.push(tail);
                        } else if let Some(output) = &mut output {
                            let _ = output.write_all(&tail);
                        }
                    }
                }
                Err(e) if door.is_some() && e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if capture.draining() {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    // A code/PIN prompt cannot be answered. Thirty seconds is
                    // deliberately shorter than the ten minutes of an approval for sudo,
                    // avoiding an unattended authentication conversation.
                    if !prompted
                        && safe
                        && !seen
                        && !stderr_eof
                        && !command_input.as_ref().is_some_and(|input| input.waiting())
                        && started.elapsed() >= super::input::PROMPT_LIMIT
                    {
                        failure = Some(Refusal::SudoNonPasswordPrompt);
                        break;
                    }
                    let pid = latch
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pid;
                    if door.is_none()
                        && unsafe { libc::kill(pid as i32, 0) } < 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => {
                    // After the first prompt sudo has the password, so the
                    // command may be running.
                    failure = Some(nothing(if prompted {
                        NothingGiven::SudoOutputLost
                    } else {
                        NothingGiven::HandoffFailed
                    }));
                    break;
                }
            }
            if let Some(relay) = command_input.as_mut().filter(|_| !capture.draining()) {
                if seen {
                    drop(approved.take());
                }
                if relay.relay(&mut input, seen, approved.is_none()).is_err() {
                    failure = Some(nothing(NothingGiven::HandoffFailed));
                    break;
                }
                if !seen && relay.timed_out(started, password_written) {
                    // The waiter signals and reaps before closing this pipe.
                    // Closing it here would deliver EOF to an unverified reader.
                    *capture
                        .stalled_input
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = input.take();
                    break;
                }
            }
        }
        drop(approved.take());
        drop(input.take());
        if let Some(failure) = failure {
            let pid = latch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pid;
            unsafe {
                libc::kill(-(pid as i32), libc::SIGTERM);
            }
            return Some(failure);
        } else if seen
            || prompted
            || latch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .never_write
        {
            if let Some(relay) = &mut relay_output {
                while !relay.ready() && !door.is_some_and(output::Forwarding::stopped) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if !door.is_some_and(output::Forwarding::stopped) {
                    relay.push(parser.pending);
                    while !relay.ready() && !door.is_some_and(output::Forwarding::stopped) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            } else if let Some(output) = &mut output {
                let _ = output.write_all(&parser.pending);
            }
        }
        if !asked {
            log.ended(CardEnd::NotAskedFor);
        }
        None
    }
}

#[cfg(unix)]
pub use execution::{discard, run_async, wait_for_person, with_handoff, Handoff, PersonWait};
#[cfg(unix)]
pub(crate) use execution::{
    finish_capture, name_task, pending, poll_capture_drain, record_spawn_refusal, spawn,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use execution::{
    finish_door_input, start_at_door, stop_door_input, take_stalled_input, StartIo,
};

/// Reports a stand-in program as sudo holding root, so tests can deliver an
/// invented password without running sudo.
#[cfg(all(unix, any(test, feature = "test-support")))]
struct RootSudoForTest;

#[cfg(all(unix, any(test, feature = "test-support")))]
impl ProcessObserver for RootSudoForTest {
    fn observe(&self, pid: u32) -> Option<Observation> {
        Some(Observation {
            start: 1,
            session: pid,
            real_uid: 0,
            effective_uid: 0,
            saved_uid: 0,
            name: "sudo".into(),
            children: false,
            reaped_child_faults: 0,
        })
    }
    fn root_processes(&self, _: u32) -> Vec<u32> {
        Vec::new()
    }
}

#[cfg(unix)]
pub fn invoking_identity() -> (String, String) {
    let uid = unsafe { libc::getuid() };
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0u8; 65536];
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    let user = if status == 0 && !result.is_null() {
        unsafe { std::ffi::CStr::from_ptr(pwd.assume_init().pw_name) }
            .to_string_lossy()
            .into_owned()
    } else {
        format!("#{uid}")
    };
    let mut host = [0u8; 256];
    let computer = if unsafe { libc::gethostname(host.as_mut_ptr().cast(), host.len() - 1) } == 0 {
        String::from_utf8_lossy(host.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
    } else {
        "this computer".into()
    };
    (user, computer)
}

#[cfg(all(test, unix))]
mod tests {
    mod card_log;

    use super::*;
    use std::io::Read;
    use std::sync::Arc;

    struct FakeObserver(Mutex<Option<Observation>>);
    impl ProcessObserver for FakeObserver {
        fn observe(&self, pid: u32) -> Option<Observation> {
            self.0.lock().unwrap().clone().map(|mut value| {
                value.session = if value.session == 0 {
                    pid
                } else {
                    value.session
                };
                value
            })
        }
        fn root_processes(&self, _: u32) -> Vec<u32> {
            vec![41, 67]
        }
    }
    fn observation() -> Observation {
        Observation {
            start: 19,
            session: 0,
            real_uid: unsafe { libc::getuid() },
            effective_uid: 0,
            saved_uid: 0,
            name: "sudo".into(),
            children: false,
            reaped_child_faults: 0,
        }
    }

    #[test]
    fn sudo_file_and_every_parent_require_root_and_no_group_or_other_writes() {
        assert!(trusted_facts(0, 0o4755, true, false, true));
        assert!(trusted_facts(0, 0o755, false, true, false));
        for (uid, mode, regular, directory, file) in [
            (1, 0o4755, true, false, true),
            (0, 0o4775, true, false, true),
            (0, 0o4757, true, false, true),
            (0, 0o755, true, false, true),
            (0, 0o4755, false, true, true),
            (1, 0o755, false, true, false),
            (0, 0o775, false, true, false),
            (0, 0o757, false, true, false),
            (0, 0o755, true, false, false),
        ] {
            assert!(!trusted_facts(uid, mode, regular, directory, file));
        }
    }
    fn latch() -> Latch {
        Latch {
            pid: 42,
            start: None,
            never_write: false,
        }
    }

    #[test]
    fn every_kernel_latch_failure_is_permanent_including_a_child_between_reads() {
        let mut failures = Vec::new();
        let mut value = observation();
        value.start += 1;
        failures.push(Some(value));
        let mut value = observation();
        value.session = 99;
        failures.push(Some(value));
        let mut value = observation();
        value.real_uid = 1000;
        value.effective_uid = 1;
        value.saved_uid = 1000;
        failures.push(Some(value));
        let mut value = observation();
        value.name = "sudo-wrapper".into();
        failures.push(Some(value));
        let mut value = observation();
        value.children = true;
        failures.push(Some(value));
        let mut value = observation();
        value.reaped_child_faults = 1;
        failures.push(Some(value));
        failures.push(None);
        for failure in failures {
            let observer = FakeObserver(Mutex::new(Some(observation())));
            let mut latch = latch();
            assert!(latch.check(&observer));
            *observer.0.lock().unwrap() = failure;
            assert!(!latch.check(&observer));
            *observer.0.lock().unwrap() = Some(observation());
            assert!(
                !latch.check(&observer),
                "a later good snapshot must never reopen delivery"
            );
        }
    }

    #[test]
    fn root_id_custody_accepts_sudo_permission_frames_in_any_uid_slot() {
        let observer = FakeObserver(Mutex::new(Some(observation())));
        let mut latch = latch();
        for (real, effective, saved) in [
            (1000, 0, 0),
            (0, 1, 0),
            (0, 0, 0),
            (0, 1000, 0),
            (1000, 1000, 0),
            (0, 1000, 1000),
            (1000, 0, 1000),
        ] {
            let mut value = observation();
            value.real_uid = real;
            value.effective_uid = effective;
            value.saved_uid = saved;
            *observer.0.lock().unwrap() = Some(value);
            assert!(
                latch.check(&observer),
                "root custody must accept ({real}, {effective}, {saved})"
            );
        }
    }

    #[test]
    fn losing_all_root_ids_permanently_latches_never_write() {
        let observer = FakeObserver(Mutex::new(Some(observation())));
        let mut latch = latch();
        assert!(latch.check(&observer));
        let mut value = observation();
        value.real_uid = 1000;
        value.effective_uid = 1;
        value.saved_uid = 1000;
        *observer.0.lock().unwrap() = Some(value);
        assert!(!latch.check(&observer));
        *observer.0.lock().unwrap() = Some(observation());
        assert!(
            !latch.check(&observer),
            "a return to root cannot reopen custody after it was lost"
        );
    }

    #[test]
    fn marker_accepts_every_split_and_never_forwards_the_pre_prompt_text() {
        let marker = b"0123456789abcdef0123456789abcdef";
        for split in 0..=marker.len() {
            let mut reader = Marker {
                bytes: marker.to_vec(),
                pending: Vec::new(),
            };
            assert_eq!(reader.feed(b"lecture and untrusted PAM text", false).0, 0);
            let first = reader.feed(&marker[..split], false);
            let second = reader.feed(&marker[split..], false);
            assert_eq!(first.0 + second.0, 1);
            let (count, mut text) = reader.feed(b"command output after prompt", false);
            text.extend_from_slice(&reader.pending);
            assert_eq!(count, 0);
            assert_eq!(text, b"command output after prompt");
            assert_eq!(
                reader.feed(marker, false).0,
                1,
                "a retry is independently detected"
            );
        }
    }

    #[test]
    fn proof_diagnostics_count_raw_stderr_on_both_sides_of_a_split_marker() {
        let marker = b"0123456789abcdef0123456789abcdef";
        for split in 0..=marker.len() {
            let mut parser = Marker {
                bytes: marker.to_vec(),
                pending: Vec::new(),
            };
            let mut diagnostics = TestDiagnostics::default();
            for bytes in [
                b"introductory text".as_slice(),
                &marker[..split],
                &marker[split..],
                b"command stderr".as_slice(),
            ] {
                diagnostics.stderr(&parser, bytes);
                let _ = parser.feed(bytes, false);
            }
            assert_eq!(diagnostics.raw_lengths(), (17, 14));
            assert_eq!(diagnostics.raw_stderr_bytes, 17 + 32 + 14);
            assert!(diagnostics.summary().contains("marker_seen=true"));
        }
    }

    #[test]
    fn proof_diagnostics_preserve_the_first_latch_failure_and_its_prompt_phase() {
        let pid = 42_424_242;
        TEST_DIAGNOSTICS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap()
            .insert(pid, TestDiagnostics::default());
        let observer = FakeObserver(Mutex::new(Some(observation())));
        let mut latch = latch();
        latch.pid = pid;
        assert!(latch.check(&observer));
        {
            let mut value = observer.0.lock().unwrap();
            let value = value.as_mut().unwrap();
            value.real_uid = 1000;
            value.effective_uid = 1;
            value.saved_uid = 1000;
        }
        assert!(!latch.check(&observer));
        test_diagnostics(pid, |diagnostics| {
            diagnostics.first_marker_offset = Some(0);
            diagnostics.marker_bytes = 32;
            diagnostics.raw_stderr_bytes = 32;
            diagnostics.writes = 1;
        });
        *observer.0.lock().unwrap() = None;
        assert!(!latch.check(&observer));
        let diagnostics = execution::take_diagnostics(pid);
        let failure = diagnostics.first_latch_failure.as_ref().unwrap();
        assert_eq!(failure.check, "no_root_uid");
        assert_eq!(failure.observation.as_ref().unwrap().effective_uid, 1);
        assert!(!failure.marker_seen);
        assert_eq!(failure.writes, 0);
        assert!(diagnostics.first_observation.is_some());
    }

    /// sudo runs as root. A reader that fails for other users' processes would
    /// refuse every password on a Mac.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_ordinary_user_can_observe_a_root_process_and_its_children() {
        let launchd = SystemObserver.observe(1).expect("launchd is readable");
        assert_eq!(launchd.name, "launchd");
        assert_eq!(
            (launchd.real_uid, launchd.effective_uid, launchd.saved_uid),
            (0, 0, 0)
        );
        assert!(launchd.start > 0);
        assert!(launchd.children);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proof_diagnostics_identify_an_unreadable_proc_file_without_saving_its_contents() {
        let pid = u32::MAX;
        TEST_DIAGNOSTICS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap()
            .insert(pid, TestDiagnostics::default());
        assert!(SystemObserver.observe(pid).is_none());
        let diagnostics = execution::take_diagnostics(pid);
        assert!(diagnostics
            .first_proc_read_error
            .unwrap()
            .starts_with(&format!("/proc/{pid}/stat:")));
    }

    #[test]
    fn root_survivor_notice_uses_only_root_processes_in_the_observed_session() {
        let observer = FakeObserver(Mutex::new(Some(observation())));
        let notice = root_notice(&observer, 42).unwrap().refusal().render();
        assert!(notice.contains("41") && notice.contains("67"));
        assert_eq!(
            super::super::refusal::Refusal::SudoRootLeftRunning { pids: &[41, 67] }.code(),
            "sudo_root_left_running"
        );
    }

    #[test]
    fn explicit_self_account_resolves_login_name_and_numeric_uid() {
        assert!(account_is_self(&invoking_identity().0));
        assert!(account_is_self(&format!("#{}", unsafe { libc::getuid() })));
        assert!(!account_is_self("aft-no-such-account-37542"));
    }

    fn handoff(
        password: &[u8],
        argv: Vec<String>,
    ) -> (
        Handoff,
        Arc<crate::local_secret::approval::Authorization>,
        tempfile::TempDir,
    ) {
        let (approved, authorization, root) = run_async(
            crate::local_secret::approval::sudo_approved_for_test(password.to_vec()),
        );
        let registry = crate::bash_background::BgTaskRegistry::default();
        registry.set_local_secret_scrubbing(true);
        let stamp = serde_json::from_value(serde_json::json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"head","ref":"head","scope_epoch":1,"owner_authorized":true})).unwrap();
        (
            Handoff {
                argv,
                approved,
                registry,
                session: "fake-session".into(),
                mask_scope: stamp,
            },
            authorization,
            root,
        )
    }
    fn fake_argv() -> Vec<String> {
        vec![
            "/usr/bin/sudo".into(),
            "-S".into(),
            "-k".into(),
            "--".into(),
            "apt".into(),
            "install".into(),
            "x".into(),
        ]
    }

    #[test]
    fn unconsumed_or_mismatched_handoff_refuses_and_leaves_normal_spawn_unaffected() {
        let argv = fake_argv();
        let (launch, _, _root) = handoff(b"tiny", argv.clone());
        assert_eq!(
            with_handoff(launch, || ()).unwrap_err().render(),
            "sudo did not start, so the command did not run; run the command again."
        );
        assert!(!pending());
        let root = tempfile::tempdir().unwrap();
        let out = std::fs::File::create(root.path().join("out")).unwrap();
        let err = std::fs::File::create(root.path().join("err")).unwrap();
        assert!(
            spawn("normal bash", root.path(), root.path(), out, err, true)
                .unwrap()
                .is_none()
        );
        let (launch, _, _owner) = handoff(b"tiny", argv);
        let out = std::fs::File::create(root.path().join("out")).unwrap();
        let err = std::fs::File::create(root.path().join("err")).unwrap();
        let result = with_handoff(launch, || {
            spawn("different argv", root.path(), root.path(), out, err, true)
        })
        .unwrap();
        assert_eq!(result.unwrap_err().code(), "sudo_not_started");
        assert!(!pending());
    }

    #[test]
    fn revoke_after_approval_before_spawn_prevents_even_a_non_prompting_fake_sudo() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        let marker = root.path().join("command-ran");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let (launch, authorization, _owner) = handoff(b"tiny", argv);
        let (ready, reached) = std::sync::mpsc::channel();
        let (released, resume) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            reached.recv().unwrap();
            authorization.revoke();
            released.send(()).unwrap();
        });
        ready.send(()).unwrap();
        resume.recv().unwrap();
        worker.join().unwrap();
        let registry = launch.registry.clone();
        let observer: Arc<dyn ProcessObserver> =
            Arc::new(FakeObserver(Mutex::new(Some(observation()))));
        let result = execution::with_test_process(executable, observer, || {
            with_handoff(launch, || {
                registry.spawn(
                    crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                    &text,
                    "fake-session".into(),
                    root.path().into(),
                    std::collections::HashMap::new(),
                    crate::bash_background::HardKill::After(std::time::Duration::from_secs(10)),
                    None,
                    root.path().into(),
                    1,
                    true,
                    false,
                    Some(root.path().into()),
                )
            })
        });
        assert_eq!(
            result.unwrap_err().render(),
            "The Fonso or worker that asked has ended, so the command did not run."
        );
        assert!(!marker.exists());
    }

    #[test]
    fn timeout_reports_the_root_processes_left_in_its_session_from_the_process_observer() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        std::fs::write(
            &executable,
            "#!/usr/bin/python3\nimport time\ntime.sleep(30)\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let (launch, _, _owner) = handoff(b"never-prompted", argv);
        let registry = launch.registry.clone();
        let observer: Arc<dyn ProcessObserver> =
            Arc::new(FakeObserver(Mutex::new(Some(observation()))));
        let id = execution::with_test_process(executable, observer.clone(), || {
            with_handoff(launch, || {
                registry.spawn(
                    crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                    &text,
                    "fake-session".into(),
                    root.path().into(),
                    std::collections::HashMap::new(),
                    crate::bash_background::HardKill::After(std::time::Duration::from_secs(2)),
                    None,
                    root.path().into(),
                    1,
                    true,
                    false,
                    Some(root.path().into()),
                )
            })
        })
        .unwrap()
        .unwrap();
        let first = registry
            .status(
                &id,
                "fake-session",
                Some(root.path()),
                Some(root.path()),
                65536,
            )
            .unwrap();
        let pid = first.child_pid.unwrap();
        TEST_ROOT_OBSERVERS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap()
            .insert(pid, observer);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let snapshot = loop {
            let state = registry
                .status(
                    &id,
                    "fake-session",
                    Some(root.path()),
                    Some(root.path()),
                    65536,
                )
                .unwrap();
            if state.info.status.is_terminal() {
                break state;
            }
            assert!(std::time::Instant::now() < until, "timeout did not settle");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(
            snapshot.info.status,
            crate::bash_background::BgTaskStatus::TimedOut
        );
        assert_eq!(
            snapshot.sudo_refusal,
            Some(super::super::refusal::SudoRefusal::RootLeftRunning { pids: vec![41, 67] })
        );
        assert_eq!(execution::take_writes(pid), 0);
    }

    #[test]
    fn sudo_stop_returns_unconfirmed_when_the_child_keeps_capture_open() {
        use crate::bash_background::{registry::TERM_ONLY_KILL_TASKS, BgTaskStatus, HardKill};
        use std::{
            os::unix::fs::PermissionsExt,
            time::{Duration, Instant},
        };

        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        std::fs::write(
            &executable,
            "#!/bin/sh\ntrap '' TERM\n: > ready\nexec /bin/sleep 120\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let (launch, _, _owner) = handoff(b"never-prompted", argv);
        let registry = launch.registry.clone();
        let observer: Arc<dyn ProcessObserver> =
            Arc::new(FakeObserver(Mutex::new(Some(observation()))));
        let id = execution::with_test_process(executable, observer, || {
            with_handoff(launch, || {
                registry.spawn(
                    crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                    &text,
                    "fake-session".into(),
                    root.path().into(),
                    Default::default(),
                    HardKill::After(Duration::from_secs(60)),
                    None,
                    root.path().into(),
                    1,
                    true,
                    false,
                    Some(root.path().into()),
                )
            })
        })
        .unwrap()
        .unwrap();
        let pid = registry
            .status(
                &id,
                "fake-session",
                Some(root.path()),
                Some(root.path()),
                8192,
            )
            .unwrap()
            .child_pid
            .unwrap() as i32;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.path().join("ready").exists() {
            assert!(
                Instant::now() < deadline,
                "fake sudo did not install its TERM disposition"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Model a command for which the registry cannot escalate past TERM.
        TERM_ONLY_KILL_TASKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(id.clone());
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = sent.send(registry.kill(&id, "fake-session"));
        });
        // The stop's own waits add up to about 11 s. A stop that waits for the
        // child to close stderr would take the child's whole 120 s.
        let result = received.recv_timeout(Duration::from_secs(60));
        let was_alive = unsafe { libc::kill(pid, 0) } == 0;
        unsafe { libc::kill(pid, libc::SIGKILL) };
        worker.join().unwrap();
        let stop = result
            .expect("capture waited for EOF from a still-running sudo child")
            .unwrap();
        assert!(
            was_alive,
            "the fixture must still hold stderr open when stop returns"
        );
        assert_eq!(stop.info.status, BgTaskStatus::FateUnknown);
        assert_eq!(stop.exit_code, None);
        assert_eq!(execution::take_writes(pid as u32), 0);
    }

    #[test]
    fn wrong_password_notice_uses_the_table_on_foreground_status_and_completion() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        std::fs::write(
            &executable,
            r#"#!/usr/bin/python3
import os, sys
m = os.environ['SUDO_PROMPT'].encode()
with open('fake-process-pid', 'w') as stream:
    stream.write(str(os.getpid()))
os.write(2, b'pre-prompt text that must not be saved' + m)
assert sys.stdin.buffer.readline() == bytes([120, 10])
os.write(2, m)
assert sys.stdin.buffer.read() == b''
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let (launch, _, _owner) = handoff(b"x", argv);
        let registry = launch.registry.clone();
        let observer: Arc<dyn ProcessObserver> =
            Arc::new(FakeObserver(Mutex::new(Some(observation()))));
        let id = execution::with_test_process(executable, observer, || {
            with_handoff(launch, || {
                registry.spawn(
                    crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                    &text,
                    "fake-session".into(),
                    root.path().into(),
                    std::collections::HashMap::new(),
                    crate::bash_background::HardKill::After(std::time::Duration::from_secs(10)),
                    None,
                    root.path().into(),
                    1,
                    true,
                    false,
                    Some(root.path().into()),
                )
            })
        })
        .unwrap()
        .unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let snapshot = loop {
            let state = registry
                .status(
                    &id,
                    "fake-session",
                    Some(root.path()),
                    Some(root.path()),
                    65536,
                )
                .unwrap();
            if state.info.status.is_terminal() {
                break state;
            }
            assert!(
                std::time::Instant::now() < until,
                "fake sudo did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let refusal = super::super::refusal::SudoRefusal::PasswordRejected;
        let line = refusal.refusal().render();
        assert_eq!(snapshot.execution_mode.as_deref(), Some("host_sudo"));
        assert_eq!(snapshot.sudo_refusal, Some(refusal));
        assert!(
            !snapshot.output_preview.contains(&line),
            "refusal is not command output"
        );
        let raw_stderr = std::fs::read_to_string(snapshot.stderr_path.as_ref().unwrap()).unwrap();
        assert!(!raw_stderr.contains(&line));
        assert!(!raw_stderr.contains("pre-prompt"));
        let completion = loop {
            if let Some(value) = registry
                .drain_completions_for_session(Some("fake-session"))
                .into_iter()
                .find(|c| c.task_id == id)
            {
                break value;
            }
            assert!(
                std::time::Instant::now() < until,
                "completion was not queued"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(completion.output_preview.matches(&line).count(), 1);
        let pid = std::fs::read_to_string(root.path().join("fake-process-pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(execution::take_writes(pid), 1);
    }

    #[test]
    fn a_child_seen_before_the_first_marker_permanently_prevents_the_write() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        std::fs::write(
            &executable,
            r#"#!/usr/bin/python3
import os, sys
os.write(2, os.environ['SUDO_PROMPT'].encode())
assert sys.stdin.buffer.read() == b''
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let (launch, _, _owner) = handoff(b"never-send", argv);
        let mut value = observation();
        value.children = true;
        let observer: Arc<dyn ProcessObserver> = Arc::new(FakeObserver(Mutex::new(Some(value))));
        let out = std::fs::File::create(root.path().join("out")).unwrap();
        let err = std::fs::File::create(root.path().join("err")).unwrap();
        let mut child = execution::with_test_process(executable, observer, || {
            with_handoff(launch, || {
                spawn(&text, root.path(), root.path(), out, err, true)
            })
        })
        .unwrap()
        .unwrap()
        .unwrap();
        let _ = child.wait();
        let _ = finish_capture(child.id());
        assert_eq!(execution::take_writes(child.id()), 0);
        assert!(std::fs::read(root.path().join("out")).unwrap().is_empty());
    }

    #[test]
    fn sudo_commands_give_way_while_the_setting_is_on() {
        use std::os::unix::fs::PermissionsExt;
        // On a build server that lowers everything it runs, a command at normal
        // priority looks lowered too.
        #[cfg(target_os = "macos")]
        let already_lowered = {
            let ps = std::process::Command::new("/bin/sh")
                .args(["-c", "/bin/ps -o pri= -p $$; :"])
                .output()
                .unwrap();
            let priority = String::from_utf8_lossy(&ps.stdout);
            priority.trim().parse::<u32>().expect("a priority") <= 20
        };
        // SAFETY: the call takes plain integers and reads the caller's priority.
        #[cfg(not(target_os = "macos"))]
        let already_lowered = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) } >= 10;
        for give_way in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let executable = root.path().join("sudo");
            // macOS shows the lower priority only for a running thread.
            let script = "#!/usr/bin/python3\nimport os, subprocess, sys\n\
                          if sys.platform == 'darwin':\n\
                          \x20   ps = ['/bin/ps', '-o', 'pri=', '-p', str(os.getpid())]\n\
                          \x20   print(int(subprocess.check_output(ps)) <= 20)\n\
                          else:\n\
                          \x20   print(os.nice(0) >= 10)\n";
            std::fs::write(&executable, script).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            let argv = fake_argv();
            let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
            let (launch, _, _owner) = handoff(b"never-send", argv);
            let observer: Arc<dyn ProcessObserver> =
                Arc::new(FakeObserver(Mutex::new(Some(observation()))));
            let out = std::fs::File::create(root.path().join("out")).unwrap();
            let err = std::fs::File::create(root.path().join("err")).unwrap();
            let mut child = execution::with_test_process(executable, observer, || {
                with_handoff(launch, || {
                    spawn(&text, root.path(), root.path(), out, err, give_way)
                })
            })
            .unwrap()
            .unwrap()
            .unwrap();
            let _ = child.wait();
            let _ = finish_capture(child.id());
            let lowered = std::fs::read_to_string(root.path().join("out")).unwrap();
            let expected = give_way || already_lowered;
            assert_eq!(lowered.trim() == "True", expected, "give_way={give_way}");
        }
    }

    #[test]
    fn saved_root_custody_before_the_prompt_delivers_the_password_exactly_once() {
        use std::os::unix::fs::PermissionsExt;
        struct SavedRootAfterInitial(std::sync::atomic::AtomicUsize);
        impl ProcessObserver for SavedRootAfterInitial {
            fn observe(&self, pid: u32) -> Option<Observation> {
                let mut value = observation();
                value.session = pid;
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                    value.real_uid = 1000;
                    value.effective_uid = 1000;
                    value.saved_uid = 0;
                }
                Some(value)
            }
            fn root_processes(&self, _: u32) -> Vec<u32> {
                Vec::new()
            }
        }
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        std::fs::write(
            &executable,
            r#"#!/usr/bin/python3
import os, sys
os.write(2, os.environ['SUDO_PROMPT'].encode())
assert sys.stdin.buffer.readline() == bytes([120, 10])
assert sys.stdin.buffer.read() == b''
os.write(1, b'root custody accepted\n')
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let (launch, _, _owner) = handoff(b"x", argv);
        let observer = Arc::new(SavedRootAfterInitial(std::sync::atomic::AtomicUsize::new(
            0,
        )));
        let mut child = execution::with_test_process(executable, observer.clone(), || {
            with_handoff(launch, || {
                spawn(
                    &text,
                    root.path(),
                    root.path(),
                    std::fs::File::create(root.path().join("out")).unwrap(),
                    std::fs::File::create(root.path().join("err")).unwrap(),
                    true,
                )
            })
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(child.wait().unwrap().success());
        assert!(finish_capture(child.id()).is_none());
        assert_eq!(execution::take_writes(child.id()), 1);
        let diagnostics = execution::take_diagnostics(child.id());
        assert_eq!(diagnostics.first_observation.unwrap().real_uid, unsafe {
            libc::getuid()
        });
        assert!(diagnostics.first_latch_failure.is_none());
        assert!(observer.0.load(std::sync::atomic::Ordering::SeqCst) > 1);
        assert_eq!(
            std::fs::read(root.path().join("out")).unwrap(),
            b"root custody accepted\n"
        );
    }

    #[test]
    fn output_reader_sudo_card_masks_its_own_output_without_a_prior_mask() {
        use crate::bash_background::{persistence, BgTaskStatus, HardKill};
        use crate::sandbox_spawn::SpawnPlan;
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("sudo");
        std::fs::write(
            &executable,
            concat!(
                "#!/bin/sh\n",
                "printf '%s' \"$SUDO_PROMPT\" >&2\n",
                "IFS= read -r password || exit 9\n",
                "printf 'out: %s\\n' \"$password\"\n",
                "printf 'err: %s\\n' \"$password\" >&2\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let argv = fake_argv();
        let command = crate::local_secret::statement::quote_argv(&argv).unwrap();
        let password = b"stand-in-sudo-password";
        let (launch, _, _owner) = handoff(password, argv);
        let registry = launch.registry.clone();
        let observer: Arc<dyn ProcessObserver> =
            Arc::new(FakeObserver(Mutex::new(Some(observation()))));
        let task = execution::with_test_process(executable, observer, || {
            with_handoff(launch, || {
                registry.spawn(
                    SpawnPlan::Unsandboxed,
                    &command,
                    "fake-session".into(),
                    root.path().to_owned(),
                    Default::default(),
                    HardKill::After(Duration::from_secs(30)),
                    None,
                    root.path().to_owned(),
                    4,
                    true,
                    false,
                    Some(root.path().to_owned()),
                )
            })
        })
        .unwrap()
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = registry
                .status(
                    &task,
                    "fake-session",
                    Some(root.path()),
                    Some(root.path()),
                    8192,
                )
                .unwrap();
            if status.info.status.is_terminal() {
                assert_eq!(status.info.status, BgTaskStatus::Completed);
                assert!(!status.output_incomplete);
                assert!(!status.output_preview.contains("stand-in-sudo-password"));
                break;
            }
            assert!(Instant::now() < deadline, "stand-in sudo did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        let session = persistence::session_tasks_dir(root.path(), "fake-session");
        let paths = persistence::resolve_task_layout(&session, &task)
            .unwrap()
            .paths;
        assert!(!paths.control_dir.join("output-reader").exists());
        for (path, prefix) in [(paths.stdout, b"out: "), (paths.stderr, b"err: ")] {
            let bytes = std::fs::read(path).unwrap();
            assert!(bytes.starts_with(prefix));
            assert!(bytes
                .windows(b"{{ck-secret:local-".len())
                .any(|window| window == b"{{ck-secret:local-"));
            assert!(!bytes
                .windows(password.len())
                .any(|window| window == password));
        }
        registry.shutdown();
    }

    #[test]
    fn fake_sudo_receives_exact_short_and_empty_passwords_with_agent_lifetime_masks() {
        use std::os::unix::fs::PermissionsExt;
        for password in [b"short".as_slice(), b"".as_slice()] {
            let root = tempfile::tempdir().unwrap();
            let executable = root.path().join("sudo");
            let expected: Vec<u8> = password.iter().copied().chain([b'\n']).collect();
            let script = format!(
                r#"#!/usr/bin/python3
import os, sys
assert sys.argv[1:] == ['-S', '-k', '--', 'apt', 'install', 'x']
allowed = {{'PATH', 'LC_ALL', 'SUDO_PROMPT'}}
if sys.platform == 'darwin':
    # Apple's Python launcher inserts its own development-tool lookup names.
    allowed |= {{'CPATH', 'LIBRARY_PATH', 'MANPATH', 'SDKROOT', '__CF_USER_TEXT_ENCODING'}}
assert set(os.environ) <= allowed
m = os.environ['SUDO_PROMPT'].encode()
os.write(2, b'lecture before password\n' + m[:11])
os.write(2, m[11:])
assert sys.stdin.buffer.readline() == bytes({expected:?})
assert sys.stdin.buffer.read() == b''
os.write(1, b'command ran\n')
"#
            );
            std::fs::write(&executable, script).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            let argv = fake_argv();
            let text = crate::local_secret::statement::quote_argv(&argv).unwrap();
            let (launch, _, _owner) = handoff(password, argv);
            let registry = launch.registry.clone();
            let head = launch.mask_scope.clone();
            let out_path = root.path().join("out");
            let err_path = root.path().join("err");
            let out = std::fs::File::create(&out_path).unwrap();
            let err = std::fs::File::create(&err_path).unwrap();
            let observer: Arc<dyn ProcessObserver> =
                Arc::new(FakeObserver(Mutex::new(Some(observation()))));
            let mut child = execution::with_test_process(executable, observer, || {
                with_handoff(launch, || {
                    spawn(&text, root.path(), root.path(), out, err, true)
                })
            })
            .unwrap()
            .unwrap()
            .unwrap();
            assert!(child.wait().unwrap().success());
            let _ = finish_capture(child.id());
            assert_eq!(execution::take_writes(child.id()), 1);
            assert_eq!(std::fs::read(&out_path).unwrap(), b"command ran\n");
            let mut error = Vec::new();
            std::fs::File::open(err_path)
                .unwrap()
                .read_to_end(&mut error)
                .unwrap();
            assert!(!error.windows(5).any(|w| w == b"short"));
            assert!(!error.windows(7).any(|w| w == b"lecture"));
            if password.is_empty() {
                assert!(
                    registry.live_scope_stamps().is_empty(),
                    "zero bytes need no mask"
                );
            } else {
                assert_eq!(registry.live_scope_stamps(), vec![head.clone()]);
                let mut run = head.clone();
                run.kind = subc_protocol::scope::ScopeKind::Ephemeral;
                run.scope_ref = "run".into();
                registry.kill_scope(&run);
                assert_eq!(
                    registry.live_scope_stamps(),
                    vec![head.clone()],
                    "the mask must survive the program's end"
                );
                registry.kill_scope(&head);
                assert!(registry.live_scope_stamps().is_empty());
            }
        }
    }
}

// The tracked script provisions a throwaway sudo user inside an admitted
// disposable Linux VM. Ordinary tests never run sudo.
#[cfg(all(test, target_os = "linux"))]
mod real_sudo_proof {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn case(
        root: &Path,
        name: &str,
        words: &[String],
        password: &[u8],
    ) -> (
        std::process::ExitStatus,
        Vec<u8>,
        Vec<u8>,
        usize,
        Option<super::super::refusal::SudoRefusal>,
        String,
    ) {
        use std::os::unix::process::ExitStatusExt;
        let (approved, _, _owner) = run_async(super::super::approval::sudo_approved_for_test(
            password.to_vec(),
        ));
        let registry = crate::bash_background::BgTaskRegistry::default();
        registry.set_local_secret_scrubbing(true);
        let scope = serde_json::from_value(serde_json::json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"head","ref":"real-sudo-proof","scope_epoch":1,"owner_authorized":true})).unwrap();
        let mut argv = vec![
            "/usr/bin/sudo".into(),
            "-S".into(),
            "-k".into(),
            "--".into(),
        ];
        argv.extend_from_slice(words);
        let text = super::super::statement::quote_argv(&argv).unwrap();
        let launch = Handoff {
            argv,
            approved,
            registry,
            session: format!("proof-{name}"),
            mask_scope: scope,
        };
        let out_path = root.join(format!("{name}.stdout"));
        let err_path = root.join(format!("{name}.stderr"));
        let mut child = with_handoff(launch, || spawn(&text, root, root,
            std::fs::File::create(&out_path).unwrap(), std::fs::File::create(&err_path).unwrap(), true))
            .unwrap_or_else(|error| panic!("{name}: pre-spawn refusal={error:?}; status=not_spawned writes=0 raw_stderr_total=0"))
            .unwrap_or_else(|error| panic!("{name}: spawn refusal={error:?}; status=not_spawned writes=0 raw_stderr_total=0"))
            .unwrap_or_else(|| panic!("{name}: handoff was not consumed; status=not_spawned writes=0 raw_stderr_total=0"));
        let deadline = Instant::now() + Duration::from_secs(40);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let mut diagnostics = None;
                test_diagnostics(child.id(), |value| diagnostics = Some(value.clone()));
                let diagnostics = diagnostics.unwrap_or_default();
                panic!(
                    "{name}: deadline exceeded; status=running writes={} refusal=pending {}",
                    diagnostics.writes,
                    diagnostics.summary()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let refusal = finish_capture(child.id());
        let writes = execution::take_writes(child.id());
        let diagnostics = execution::take_diagnostics(child.id());
        let out = std::fs::read(out_path).unwrap();
        let err = std::fs::read(err_path).unwrap();
        let details = format!("case={name} status={status} code={:?} signal={:?} writes={writes} refusal={refusal:?} stdout_len={} saved_stderr_len={} {}",
            status.code(), status.signal(), out.len(), err.len(), diagnostics.summary());
        println!("{details}");
        for bytes in [&out, &err] {
            assert!(
                !bytes
                    .windows(password.len())
                    .any(|window| window == password),
                "password reached captured output; {details}"
            );
        }
        (status, out, err, writes, refusal, details)
    }

    #[test]
    #[ignore = "only scripts/local-secret-real-sudo.sh on an admitted disposable Linux VM"]
    fn real_sudo_stdin_proof() {
        let motor_job = std::env::var_os("MOTOR_CALLER_WORKSPACE")
            .is_some_and(|value| !value.is_empty())
            && Path::new("/run/motor").is_dir();
        assert!(
            motor_job || Path::new("/etc/aft-disposable-vm").is_file(),
            "not a disposable job or provisioned measurement VM; status=not_spawned writes=0"
        );
        assert_ne!(
            unsafe { libc::getuid() },
            0,
            "proof must invoke sudo as the throwaway user; status=not_spawned writes=0"
        );
        assert!(
            trusted_binary(),
            "real sudo failed ownership/setuid checks; status=not_spawned writes=0"
        );
        crate::secret_proxy::protect_secret_process().unwrap();
        let root = std::path::PathBuf::from(
            std::env::var_os("AFT_REAL_SUDO_PROOF_DIR").expect("script-only proof directory"),
        );
        let password = zeroize::Zeroizing::new(std::fs::read(root.join("password")).unwrap());
        assert!(
            !password.is_empty(),
            "proof password file was empty; status=not_spawned writes=0"
        );
        let (status, out, err, writes, refusal, details) = case(
            &root,
            "password",
            &["/usr/bin/id".into(), "-u".into()],
            &password,
        );
        assert!(status.success(), "password case refused; {details}");
        assert!(out == b"0\n", "root uid output differed; {details}");
        assert_eq!(writes, 1, "password write count differed; {details}");
        assert!(err.is_empty(), "pre-marker sudo text was saved; {details}");
        assert!(
            refusal.is_none(),
            "password case returned a refusal; {details}"
        );
        println!("password: one write, command ran as uid 0, output captured, pre-marker stderr discarded");
        let (status, out, _, writes, _, details) = case(
            &root,
            "nopasswd",
            &["/usr/bin/printf".into(), "aft-nopass".into()],
            &password,
        );
        assert!(status.success(), "NOPASSWD command failed; {details}");
        assert!(out == b"aft-nopass", "NOPASSWD output differed; {details}");
        assert_eq!(writes, 0, "NOPASSWD wrote a password; {details}");
        println!("NOPASSWD: zero writes; approved Material destroyed after capture");
        let (status, out, err, writes, refusal, details) = case(
            &root,
            "wrong",
            &["/usr/bin/id".into(), "-u".into()],
            b"incorrect-proof-password",
        );
        assert!(
            !status.success(),
            "wrong password unexpectedly succeeded; {details}"
        );
        assert!(
            out.is_empty(),
            "wrong-password command produced stdout; {details}"
        );
        assert_eq!(writes, 1, "wrong-password write count differed; {details}");
        assert!(
            err.is_empty(),
            "wrong-password refusal reached captured stderr; {details}"
        );
        assert_eq!(
            refusal,
            Some(super::super::refusal::SudoRefusal::PasswordRejected),
            "wrong-password refusal differed; {details}"
        );
        println!("wrong password: one write, approved refusal, no retry");
        let (status, out, err, writes, refusal, details) = case(
            &root,
            "requiretty",
            &["/usr/bin/printf".into(), "aft-requiretty".into()],
            &password,
        );
        assert!(
            !status.success(),
            "requiretty unexpectedly succeeded; {details}"
        );
        assert!(out.is_empty(), "requiretty produced stdout; {details}");
        assert_eq!(writes, 0, "requiretty wrote a password; {details}");
        assert!(
            err.is_empty(),
            "requiretty refusal reached captured stderr; {details}"
        );
        assert_eq!(
            refusal,
            Some(super::super::refusal::SudoRefusal::RequiresTerminal),
            "requiretty refusal differed; {details}"
        );
        println!("requiretty: zero writes, approved terminal refusal");
        let own = format!("sudo -u '#{}' /usr/bin/id", unsafe { libc::getuid() });
        let parsed = super::super::sudo_shape::parse(&own).unwrap();
        assert_eq!(validate_account(&parsed).unwrap_err().code(), "sudo_self_account",
            "self-account refusal differed; status=not_spawned writes=0 latch=not_observed raw_stderr_total=0");
        println!("self account: refused before spawn");
        let program = root.join("post-auth-marker.py");
        let (_, _, _, writes, _, details) = case(
            &root,
            "postauth",
            &[
                "/usr/bin/python3".into(),
                program.to_string_lossy().into_owned(),
            ],
            &password,
        );
        assert_eq!(
            writes, 0,
            "post-authentication marker wrote a password; {details}"
        );
        println!("post-authentication command marker: zero writes");
    }
}
