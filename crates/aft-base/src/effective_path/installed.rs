//! Finds a program on Windows that AFT's own search path doesn't lead to yet,
//! or that lies behind a Store app's alias.

use std::ffi::OsString;
use std::path::PathBuf;

/// [`super::which`], and on Windows also through the `Path` as it is set now:
/// a program installed a moment ago isn't on the path that AFT started with. A
/// Store app's alias is followed, because only Windows' own start of programs
/// understands it; a sandbox doesn't.
pub fn which_installed(program: &str) -> which::Result<PathBuf> {
    let found = super::which(program);
    #[cfg(windows)]
    let found = found
        .or_else(|error| {
            let path = super::reread::registry_path().ok_or(error)?;
            which::which_in(
                program,
                Some(path),
                std::env::current_dir().unwrap_or_default(),
            )
        })
        .map(|path| windows::behind_alias(&path).unwrap_or(path));
    found
}

/// The search paths that [`which_installed`] looks in now. What it found while
/// they were different is out of date.
pub fn installed_search_path() -> Vec<OsString> {
    let paths = super::search_path().into_iter();
    #[cfg(windows)]
    let paths = paths.chain(super::reread::registry_path());
    paths.collect()
}

/// The program that a Store app's alias stands for, from the alias's reparse
/// data: a header of eight bytes, a version, then texts that each end with a
/// zero. They are the package, the app in it, and the program's path.
#[cfg(any(windows, test))]
fn alias_target(data: &[u8]) -> Option<String> {
    const TAG: u32 = 0x8000_001b;
    let word = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    if word(0)? != TAG || word(8)? != 3 {
        return None;
    }
    let units: Vec<u16> = data[12..]
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect();
    let target = units.split(|unit| *unit == 0).nth(2)?;
    String::from_utf16(target)
        .ok()
        .filter(|path| !path.is_empty())
}

#[cfg(windows)]
mod windows {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    /// `None` when `path` is no alias, or its program isn't there.
    pub(super) fn behind_alias(path: &Path) -> Option<PathBuf> {
        // Reading reparse data needs no access to the file's content.
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        // The most that Windows stores for one file.
        let mut data = vec![0u8; 16 * 1024];
        let mut length = 0;
        // SAFETY: `data` is writable for the given size and outlives the call,
        // and `file` is open.
        let read = unsafe {
            DeviceIoControl(
                file.as_raw_handle().cast(),
                FSCTL_GET_REPARSE_POINT,
                std::ptr::null(),
                0,
                data.as_mut_ptr().cast(),
                data.len() as u32,
                &mut length,
                std::ptr::null_mut(),
            )
        };
        if read == 0 {
            return None;
        }
        let target = PathBuf::from(super::alias_target(data.get(..length as usize)?)?);
        (target.is_absolute() && target.is_file()).then_some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::alias_target;

    fn alias(tag: u32, texts: &[&str]) -> Vec<u8> {
        let mut data = tag.to_le_bytes().to_vec();
        data.extend([0; 4]);
        data.extend(3u32.to_le_bytes());
        for text in texts {
            data.extend(text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        }
        data
    }

    #[test]
    fn an_alias_names_its_program() {
        let program = r"C:\Program Files\WindowsApps\Microsoft.PowerShell_7.7.1.0_arm64__8wekyb3d8bbwe\pwsh.exe";
        let texts = [
            "Microsoft.PowerShell_8wekyb3d8bbwe",
            "Microsoft.PowerShell_8wekyb3d8bbwe!App",
            program,
            "0",
        ];
        assert_eq!(alias_target(&alias(0x8000_001b, &texts)).unwrap(), program);
        assert!(
            alias_target(&alias(0xa000_000c, &texts)).is_none(),
            "a link"
        );
        assert!(alias_target(&alias(0x8000_001b, &texts[..2])).is_none());
        assert!(alias_target(&[]).is_none());
    }
}
