//! Kernel process data for a best-effort, read-only by-name signal check.

use super::ProcessIdentity;

pub struct Process {
    pub identity: ProcessIdentity,
    pub parent: u32,
    pub group: i32,
    #[cfg(target_os = "linux")]
    name: String,
    #[cfg(target_os = "macos")]
    uid: u32,
}

impl Process {
    #[cfg(target_os = "linux")]
    pub fn read(pid: u32) -> Option<Self> {
        let identity = ProcessIdentity::of(pid)?;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (name, state, parent, group) = super::proc_relationships(&stat)?;
        if matches!(state, "Z" | "X") || !ProcessIdentity::of(pid)?.same_process(&identity) {
            return None;
        }
        Some(Self {
            identity,
            parent,
            group,
            name: name.into(),
        })
    }

    #[cfg(target_os = "macos")]
    pub fn read(pid: u32) -> Option<Self> {
        let row = super::macos_kinfo(pid)?;
        (!row.has_exited()).then_some(Self {
            identity: ProcessIdentity::from_epoch(pid, row.started_at_us? / 1_000),
            parent: row.ppid,
            group: row.pgid,
            uid: row.ruid,
        })
    }

    #[cfg(target_os = "macos")]
    pub fn matches_killall(&self, names: &[String]) -> bool {
        let uid = unsafe { libc::getuid() };
        if uid != 0 && uid != self.uid {
            return false;
        }
        // Apple's killall uses the basename of argv[0], not p_comm.
        super::macos_argv(self.identity.pid).is_some_and(|args| {
            args.first()
                .is_some_and(|program| names.iter().any(|name| basename(program) == name))
        })
    }

    #[cfg(target_os = "linux")]
    pub fn matches_killall(&self, names: &[String]) -> bool {
        // psmisc reads comm first. When it might be truncated, it looks for
        // a basename in cmdline with that prefix, falling back to the prefix
        // alone when it can't recover a long name (the default without -e).
        if self.name.len() != 15 {
            return names.contains(&self.name);
        }
        let args = std::fs::read(format!("/proc/{}/cmdline", self.identity.pid));
        let long = args.as_deref().ok().and_then(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .filter_map(|arg| std::str::from_utf8(arg).ok())
                .map(basename)
                .find(|base| base.starts_with(&self.name))
        });
        names
            .iter()
            .any(|name| long.map_or_else(|| name.starts_with(&self.name), |long| name == long))
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(target_os = "linux")]
pub fn pids() -> Option<Vec<u32>> {
    Some(
        std::fs::read_dir("/proc")
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect(),
    )
}

#[cfg(target_os = "macos")]
pub fn pids() -> Option<Vec<u32>> {
    #[link(name = "proc")]
    extern "C" {
        fn proc_listallpids(buffer: *mut libc::c_void, size: libc::c_int) -> libc::c_int;
    }
    let estimate = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    let mut pids = vec![0_u32; usize::try_from(estimate).ok()?.checked_add(128)?];
    let size = i32::try_from(std::mem::size_of_val(pids.as_slice())).ok()?;
    let count =
        usize::try_from(unsafe { proc_listallpids(pids.as_mut_ptr().cast(), size) }).ok()?;
    if count >= pids.len() {
        return None;
    }
    pids.truncate(count);
    Some(pids)
}
