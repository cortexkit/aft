use super::Opened;
use std::ffi::CStr;
use std::mem::{size_of, MaybeUninit};
use std::os::unix::ffi::OsStrExt;

const PROC_PIDTBSDINFO: i32 = 3;
const PROC_PIDREGIONPATHINFO: i32 = 8;
const SSTOP: u32 = 4;

#[repr(C)]
struct BsdInfo {
    flags: u32,
    status: u32,
    rest: [u64; 16],
}

// Layout of XNU's proc_regionwithpathinfo, with only the fields used below
// named. The vnode stat is reported by the VM region query, not by a path lookup.
#[repr(C)]
struct Region {
    protection: u32,
    region_info: [u32; 19],
    address: u64,
    size: u64,
    device: u32,
    mode: u16,
    links: u16,
    inode: u64,
    vnode_info: [u64; 17],
    path: [libc::c_char; 1024],
}

#[link(name = "proc")]
extern "C" {
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut libc::c_void, size: i32) -> i32;
}

fn info<T>(pid: i32, flavor: i32, offset: u64) -> Option<T> {
    let mut buffer = MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as i32;
    let read = unsafe { proc_pidinfo(pid, flavor, offset, buffer.as_mut_ptr().cast(), size) };
    (read == size).then(|| unsafe { buffer.assume_init() })
}

pub(in super::super) fn find(pid: u32, target: &Opened) -> Option<u32> {
    let stopped =
        || info::<BsdInfo>(pid as i32, PROC_PIDTBSDINFO, 0).is_some_and(|p| p.status == SSTOP);
    let mut path = [0; 4096];
    let actual_path = || {
        let length =
            unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
        length > 0
            && CStr::from_bytes_until_nul(&path)
                .is_ok_and(|value| value.to_bytes() == target.resolved.as_os_str().as_bytes())
    };
    if !stopped() || !actual_path() {
        return None;
    }
    let mut address = 0;
    for _ in 0..1024 {
        let region = info::<Region>(pid as i32, PROC_PIDREGIONPATHINFO, address)?;
        let end = region.address.checked_add(region.size)?;
        if end <= address {
            return None;
        }
        address = end;
        if region.protection & libc::PROT_EXEC as u32 != 0
            && u64::from(region.device) == target.identity.file.device
            && region.inode == target.identity.file.inode
        {
            // The replacement is still suspended: user code hasn't mapped
            // any images (or inherited a mapping from the previous process).
            return stopped().then_some(pid);
        }
    }
    None
}
