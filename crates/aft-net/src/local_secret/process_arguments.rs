//! Read process arguments and working directory after caller identity verification.

#[cfg(windows)]
use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
pub fn process_arguments(pid: u32) -> Option<(Vec<String>, PathBuf)> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.last() != Some(&0) {
        return None;
    }
    let argv = bytes[..bytes.len() - 1]
        .split(|c| *c == 0)
        .map(|arg| String::from_utf8(arg.to_vec()).ok())
        .collect::<Option<Vec<_>>>()?;
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    (!argv.is_empty() && cwd.is_absolute()).then_some((argv, cwd))
}

#[cfg(target_os = "macos")]
pub fn process_arguments(pid: u32) -> Option<(Vec<String>, PathBuf)> {
    use std::os::unix::ffi::OsStrExt;
    let mut mib = [libc::CTL_KERN, 49, i32::try_from(pid).ok()?]; // KERN_PROCARGS2
    let mut size = 0;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut bytes = vec![0; size];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    let mut offset = 4 + bytes.get(4..)?.iter().position(|c| *c == 0)?;
    while bytes.get(offset) == Some(&0) {
        offset += 1;
    }
    let mut argv = Vec::new();
    for _ in 0..usize::try_from(argc).ok()? {
        let end = offset + bytes.get(offset..size)?.iter().position(|c| *c == 0)?;
        argv.push(std::str::from_utf8(&bytes[offset..end]).ok()?.to_owned());
        offset = end + 1;
    }
    // Darwin's proc_vnodepathinfo contains cwd and root vnode_info_path records.
    // libproc 0.14 does not expose this layout or implement pidcwd on Darwin.
    #[repr(C)]
    struct VInfoStat {
        dev: u32,
        mode: u16,
        nlink: u16,
        ino: u64,
        uid: u32,
        gid: u32,
        atime: i64,
        atime_nsec: i64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        birthtime: i64,
        birthtime_nsec: i64,
        size: i64,
        blocks: i64,
        block_size: i32,
        flags: u32,
        generation: u32,
        raw_device: u32,
        spare: [i64; 2],
    }
    #[repr(C)]
    struct VnodeInfo {
        stat: VInfoStat,
        vnode_type: i32,
        pad: i32,
        fsid: [i32; 2],
    }
    #[repr(C)]
    struct VnodePath {
        info: VnodeInfo,
        path: [libc::c_char; libc::MAXPATHLEN as usize],
    }
    #[repr(C)]
    struct VnodePaths {
        cwd: VnodePath,
        root: VnodePath,
    }
    #[link(name = "proc")]
    extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut libc::c_void,
            size: i32,
        ) -> i32;
    }
    let mut info: VnodePaths = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<VnodePaths>() as i32;
    if unsafe {
        proc_pidinfo(
            pid as i32,
            9,
            0,
            (&mut info as *mut VnodePaths).cast(),
            size,
        )
    } != size
    {
        return None;
    }
    let cwd = info.cwd.path;
    let end = cwd.iter().position(|c| *c == 0)?;
    let path = cwd[..end].iter().map(|c| *c as u8).collect::<Vec<_>>();
    Some((argv, PathBuf::from(std::ffi::OsStr::from_bytes(&path))))
}

#[cfg(windows)]
pub fn process_arguments(pid: u32) -> Option<(Vec<String>, PathBuf)> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::OpenProcess;
    #[repr(C)]
    struct Unicode {
        length: u16,
        maximum: u16,
        buffer: *const u16,
    }
    #[repr(C)]
    struct Basic {
        reserved: *mut std::ffi::c_void,
        peb: *mut std::ffi::c_void,
        rest: [usize; 4],
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process: *mut std::ffi::c_void,
            class: u32,
            out: *mut std::ffi::c_void,
            size: u32,
            used: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn ReadProcessMemory(
            process: *mut std::ffi::c_void,
            base: *const std::ffi::c_void,
            out: *mut std::ffi::c_void,
            size: usize,
            used: *mut usize,
        ) -> i32;
    }
    let raw = unsafe { OpenProcess(0x0400 | 0x0010, 0, pid) }; // QUERY_INFORMATION | VM_READ
    if raw.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut size = 0;
    unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            60,
            std::ptr::null_mut(),
            0,
            &mut size,
        );
    }
    if size == 0 || size as usize > 1024 * 1024 {
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    if unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            60,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } < 0
    {
        return None;
    }
    let text = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<Unicode>()) };
    let begin = (text.buffer as usize).checked_sub(buffer.as_ptr() as usize)?;
    let end = begin.checked_add(text.length as usize)?;
    let command = buffer
        .get(begin..end)?
        .chunks_exact(2)
        .map(|b| u16::from_ne_bytes([b[0], b[1]]))
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut argc = 0;
    let args =
        unsafe { windows_sys::Win32::UI::Shell::CommandLineToArgvW(command.as_ptr(), &mut argc) };
    if args.is_null() {
        return None;
    }
    let argv = (|| {
        let mut result = Vec::new();
        for i in 0..argc as usize {
            let p = unsafe { *args.add(i) };
            let mut len = 0;
            while unsafe { *p.add(len) } != 0 {
                len += 1;
            }
            result.push(String::from_utf16(unsafe { std::slice::from_raw_parts(p, len) }).ok()?);
        }
        Some(result)
    })();
    unsafe {
        windows_sys::Win32::Foundation::LocalFree(args.cast());
    }
    let argv = argv?;
    let mut basic: Basic = unsafe { std::mem::zeroed() };
    if unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            0,
            (&mut basic as *mut Basic).cast(),
            std::mem::size_of::<Basic>() as u32,
            &mut size,
        )
    } < 0
    {
        return None;
    }
    // Read the process environment block (PEB) and its process-parameters
    // structure at native pointer width. Refuse cross-bitness reads that cannot
    // be validated, rather than guessing where the working directory lives.
    let read = |address: usize, bytes: &mut [u8]| -> Option<()> {
        let mut used = 0;
        (unsafe {
            ReadProcessMemory(
                process.as_raw_handle(),
                address as *const _,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut used,
            )
        } != 0
            && used == bytes.len())
        .then_some(())
    };
    let mut pointer = [0u8; std::mem::size_of::<usize>()];
    read(
        basic.peb as usize
            + if cfg!(target_pointer_width = "64") {
                0x20
            } else {
                0x10
            },
        &mut pointer,
    )?;
    let parameters = usize::from_ne_bytes(pointer);
    let mut current = vec![0; std::mem::size_of::<Unicode>()];
    read(
        parameters
            + if cfg!(target_pointer_width = "64") {
                0x38
            } else {
                0x24
            },
        &mut current,
    )?;
    let current = unsafe { std::ptr::read_unaligned(current.as_ptr().cast::<Unicode>()) };
    if current.length == 0 || current.length % 2 != 0 {
        return None;
    }
    let mut path = vec![0; current.length as usize];
    read(current.buffer as usize, &mut path)?;
    let path = path
        .chunks_exact(2)
        .map(|b| u16::from_ne_bytes([b[0], b[1]]))
        .collect::<Vec<_>>();
    use std::os::windows::ffi::OsStringExt;
    let cwd = PathBuf::from(OsString::from_wide(&path));
    (!argv.is_empty() && cwd.is_absolute()).then_some((argv, cwd))
}
