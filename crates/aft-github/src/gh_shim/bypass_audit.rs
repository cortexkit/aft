use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use serde::Serialize;
use serde_json::{json, Value};

use super::{open_plain, OperatorLabelEdit, StatePaths};

pub(super) fn append_bypass_audit(
    paths: &StatePaths,
    tuple: &str,
    repository: Option<&str>,
    now: u64,
) -> io::Result<()> {
    append_bypass_audit_record(
        paths,
        &json!({
            "as_of_unix_secs": now,
            "tuple": tuple,
            "repository": repository,
        }),
    )
}

/// Include the issue or pull request number and the labels changed so status
/// shows what the operator changed, not just that a bypass happened.
pub(super) fn append_label_bypass_audit(
    paths: &StatePaths,
    tuple: &str,
    repository: Option<&str>,
    edit: &OperatorLabelEdit,
    now: u64,
) -> io::Result<()> {
    let mut record = json!({
        "as_of_unix_secs": now,
        "tuple": tuple,
        "repository": repository,
        "labels_added": edit.labels_added,
        "labels_removed": edit.labels_removed,
    });
    record[edit.target.audit_number_field()] = json!(edit.number);
    append_bypass_audit_record(paths, &record)
}

pub(super) fn append_bypass_audit_record(paths: &StatePaths, record: &Value) -> io::Result<()> {
    append_record(paths, record, AuditOrigin::capture())
}

fn append_record(paths: &StatePaths, record: &Value, origin: AuditOrigin) -> io::Result<()> {
    #[derive(Serialize)]
    struct AuditLine<'a> {
        #[serde(flatten)]
        record: &'a Value,
        #[serde(flatten)]
        origin: AuditOrigin,
    }

    crate::private_storage::open_root(&paths.root)?;
    let mut line = serde_json::to_vec(&AuditLine { record, origin }).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut options = crate::private_storage::options();
    let mut file = open_plain(
        &paths.bypass_audit,
        options.create(true).read(true).append(true),
    )?;
    // Serialize the tail check with appends so a partial write cannot join two records.
    file.lock()?;
    if file.metadata()?.len() > 0 {
        let mut tail = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut tail)?;
        if tail != [b'\n'] {
            line.insert(0, b'\n');
        }
    }
    file.write_all(&line)?;
    // An operator bypass is allowed only after the audit record is durable enough
    // to survive a process replacement. If this returns an error we do not exec.
    aft_store::sync::sync_data(&file, &paths.bypass_audit)
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum BypassAuditReport {
    Recent {
        bypass_audit_count: Option<usize>,
        bypass_audit_recent: Option<VecDeque<Value>>,
    },
    Full {
        bypass_audit: Option<Vec<Value>>,
    },
}

pub(super) fn report(paths: &StatePaths, full: bool) -> (BypassAuditReport, Option<String>) {
    if full {
        let (bypass_audit, error) = read_bypass_audit(paths);
        return (BypassAuditReport::Full { bypass_audit }, error);
    }
    const RECENT_LIMIT: usize = 10;
    let mut count = 0;
    let mut recent = VecDeque::with_capacity(RECENT_LIMIT);
    let result = visit_bypass_audit(paths, |record| {
        count += 1;
        if recent.len() == RECENT_LIMIT {
            recent.pop_front();
        }
        recent.push_back(record);
    });
    let (bypass_audit_count, bypass_audit_recent, error) = match result {
        Ok(skipped) => (Some(count), Some(recent), skipped_message(skipped)),
        Err(error) => (None, None, Some(error)),
    };
    (
        BypassAuditReport::Recent {
            bypass_audit_count,
            bypass_audit_recent,
        },
        error,
    )
}

pub(super) fn read_bypass_audit(paths: &StatePaths) -> (Option<Vec<Value>>, Option<String>) {
    let mut records = Vec::new();
    match visit_bypass_audit(paths, |record| records.push(record)) {
        Ok(skipped) => (Some(records), skipped_message(skipped)),
        Err(error) => (None, Some(error)),
    }
}

fn skipped_message(skipped: usize) -> Option<String> {
    let noun = if skipped == 1 { "line" } else { "lines" };
    (skipped > 0).then(|| format!("bypass audit skipped {skipped} malformed {noun}"))
}

fn visit_bypass_audit(paths: &StatePaths, mut visit: impl FnMut(Value)) -> Result<usize, String> {
    let unavailable = |error| format!("bypass audit is unavailable: {error}");
    let file = match open_plain(&paths.bypass_audit, OpenOptions::new().read(true)) {
        Ok(file) => file,
        // The audit file is created on the first bypass, so absence means no entries yet.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(unavailable(error)),
    };
    let mut skipped = 0;
    for line in BufReader::new(file).split(b'\n') {
        let line = line.map_err(unavailable)?;
        match serde_json::from_slice(&line) {
            Ok(record) => visit(record),
            Err(_) => skipped += 1,
        }
    }
    Ok(skipped)
}

#[derive(Default, Serialize)]
struct AuditOrigin {
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_exe: Option<String>,
}

impl AuditOrigin {
    fn capture() -> Self {
        let cwd = std::env::current_dir().ok().map(audit_working_folder);
        let (parent_pid, parent_exe) = parent_process();
        Self {
            cwd,
            parent_pid,
            parent_exe,
        }
    }
}

fn audit_working_folder(path: PathBuf) -> String {
    // A readable cwd is still useful if it cannot be canonicalized. A non-UTF-8
    // folder name must not prevent the audit record from being written.
    path.canonicalize()
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parent_process() -> (Option<u32>, Option<String>) {
    // SAFETY: getppid has no arguments or memory preconditions.
    let pid = unsafe { libc::getppid() };
    if pid <= 0 {
        return (None, None);
    }
    (Some(pid as u32), executable_name(pid))
}

/// The programs that started this one, the nearest first, at most two.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn ancestors() -> Vec<String> {
    let (parent, name) = parent_process();
    let caller = parent
        .and_then(|pid| parent_of(pid as libc::pid_t))
        .and_then(executable_name);
    name.into_iter().chain(caller).collect()
}

#[cfg(windows)]
pub(super) fn ancestors() -> Vec<String> {
    // Windows keeps the number of a parent that has ended and can give it to a
    // new process. A real parent started before its child.
    let started = crate::process_identity::process_start_time_ms;
    let mut child = std::process::id();
    let mut names = Vec::new();
    for (pid, name) in started_by(2) {
        let (Some(parent_start), Some(child_start)) = (started(pid), started(child)) else {
            break;
        };
        let Some(name) = name.filter(|_| parent_start <= child_start) else {
            break;
        };
        names.push(name);
        child = pid;
    }
    names
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn ancestors() -> Vec<String> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn parent_of(pid: libc::pid_t) -> Option<libc::pid_t> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))?
        .trim()
        .parse()
        .ok()
        .filter(|pid| *pid > 0)
}

#[cfg(target_os = "macos")]
fn parent_of(pid: libc::pid_t) -> Option<libc::pid_t> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the call receives a writable buffer of the supplied length.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: the kernel filled the whole structure.
    let parent = unsafe { info.assume_init() }.pbi_ppid;
    libc::pid_t::try_from(parent).ok().filter(|pid| *pid > 0)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn executable_basename(path: &std::path::Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

#[cfg(target_os = "linux")]
fn executable_name(pid: libc::pid_t) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    let process = PathBuf::from(format!("/proc/{pid}"));
    let image = std::fs::read_link(process.join("exe")).ok();
    image.as_deref().and_then(executable_basename).or_else(|| {
        // The kernel name may be readable even if the executable symlink is not.
        let name = std::fs::read(process.join("comm")).ok()?;
        let name = name.strip_suffix(b"\n").unwrap_or(&name);
        executable_basename(std::ffi::OsStr::from_bytes(name).as_ref())
    })
}

#[cfg(target_os = "macos")]
fn executable_name(pid: libc::pid_t) -> Option<String> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let mut image = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: Both calls receive a writable buffer of the supplied length.
    let mut len = unsafe { libc::proc_pidpath(pid, image.as_mut_ptr().cast(), image.len() as u32) };
    if len <= 0 {
        image.fill(0);
        len = unsafe { libc::proc_name(pid, image.as_mut_ptr().cast(), image.len() as u32) };
    }
    if len <= 0 {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&image).ok()?;
    executable_basename(OsStr::from_bytes(name.to_bytes()).as_ref())
}

#[cfg(windows)]
fn parent_process() -> (Option<u32>, Option<String>) {
    match started_by(1).pop() {
        Some((pid, name)) => (Some(pid), name),
        None => (None, None),
    }
}

/// The number and the program name of the parent process, then of its parent,
/// at most `count` of them.
#[cfg(windows)]
fn started_by(count: usize) -> Vec<(u32, Option<String>)> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    fn find_process(snapshot: &OwnedHandle, pid: u32) -> Option<PROCESSENTRY32W> {
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: The handle is live and entry is writable with dwSize set.
        let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while found != 0 {
            if entry.th32ProcessID == pid {
                return Some(entry);
            }
            // SAFETY: The handle and entry still satisfy the same requirements.
            found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        None
    }

    // SAFETY: A process-only snapshot ignores the PID argument.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    // SAFETY: The successful call returned a new handle that must be closed.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut chain = Vec::new();
    let mut process = find_process(&snapshot, std::process::id());
    while let Some(pid) = process
        .map(|entry| entry.th32ParentProcessID)
        .filter(|&pid| pid != 0 && chain.len() < count)
    {
        process = find_process(&snapshot, pid);
        let name = process.and_then(|entry| {
            let name = entry.szExeFile.split(|&unit| unit == 0).next()?;
            (!name.is_empty()).then(|| String::from_utf16_lossy(name))
        });
        chain.push((pid, name));
    }
    chain
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn parent_process() -> (Option<u32>, Option<String>) {
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_origin_still_writes_a_readable_audit_line() {
        let directory = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(directory.path().to_path_buf());
        let record = json!({"as_of_unix_secs": 100, "tuple": "run delete", "repository": null});

        append_record(&paths, &record, AuditOrigin::default()).unwrap();

        let (records, error) = read_bypass_audit(&paths);
        assert!(error.is_none());
        assert_eq!(records.unwrap(), vec![record]);
    }

    #[test]
    fn cwd_falls_back_to_the_original_path_if_canonicalization_fails() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing");
        assert!(path.canonicalize().is_err());
        assert_eq!(audit_working_folder(path.clone()), path.to_string_lossy());
    }

    #[cfg(unix)]
    #[test]
    fn cwd_resolves_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let target = root.join("actual");
        let alias = root.join("alias");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        assert_eq!(audit_working_folder(alias), target.to_string_lossy());
    }
}
