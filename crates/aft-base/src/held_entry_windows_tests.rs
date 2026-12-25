//! Windows folders that are not simply open to everything: some may not be
//! listed, some carry a mark, and some lead elsewhere.
use super::*;
use std::process::Command;

fn icacls(folder: &Path, arguments: &[&str]) {
    let output = Command::new("icacls")
        .arg(folder)
        .args(arguments)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn judged(f: &Fixture, path: &Path) -> InCall {
    let judged = Some((path.to_path_buf(), path.to_path_buf()));
    InCall::enter(Places {
        root: f.root.clone(),
        content: judged.clone(),
        entry: judged,
    })
}

/// Write to `path` the way that edits do: a new file, renamed over it.
fn replace(path: &Path) -> io::Result<()> {
    use std::io::Write;
    let entry = HeldEntry::of(path)?;
    let temporary = entry.sibling("temporary");
    temporary.create_new(None)?.write_all(b"after")?;
    temporary.rename_over(&entry)
}

/// Turns the rights of this thread to open everything on or off until it is
/// dropped. With them, as an administrator can have, no denial binds.
struct BackupRights;

impl BackupRights {
    /// `None` if this account doesn't have the rights to turn on.
    fn set(are_on: bool) -> Option<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_SUCCESS};
        use windows_sys::Win32::Security::{
            AdjustTokenPrivileges, ImpersonateSelf, LookupPrivilegeValueW, SecurityImpersonation,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
        // SAFETY: every pointer refers to a value that outlives its call.
        unsafe {
            assert_ne!(ImpersonateSelf(SecurityImpersonation), 0);
            let rights = Self;
            let mut token = std::ptr::null_mut();
            let access = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
            assert_ne!(
                OpenThreadToken(GetCurrentThread(), access, 1, &mut token),
                0
            );
            let mut has_all = true;
            for name in ["SeBackupPrivilege", "SeRestorePrivilege"] {
                let mut wanted: TOKEN_PRIVILEGES = std::mem::zeroed();
                wanted.PrivilegeCount = 1;
                wanted.Privileges[0].Attributes = if are_on { SE_PRIVILEGE_ENABLED } else { 0 };
                let name = wide(Path::new(name));
                let luid = &mut wanted.Privileges[0].Luid;
                assert_ne!(
                    LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), luid),
                    0
                );
                let none = std::ptr::null_mut();
                let length = std::ptr::null_mut();
                assert_ne!(AdjustTokenPrivileges(token, 0, &wanted, 0, none, length), 0);
                has_all &= GetLastError() == ERROR_SUCCESS;
            }
            CloseHandle(token);
            (has_all || !are_on).then_some(rights)
        }
    }
}

impl Drop for BackupRights {
    fn drop(&mut self) {
        // SAFETY: takes no arguments and ends what `set` started.
        unsafe { windows_sys::Win32::Security::RevertToSelf() };
    }
}

/// Run `test` without the rights that open everything, and with them if this
/// account has them. `test` is told which.
fn with_and_without_backup_rights(test: impl Fn(bool)) {
    for are_on in [false, true] {
        let Some(_rights) = BackupRights::set(are_on) else {
            eprintln!("skipped: this account has no backup rights");
            continue;
        };
        eprintln!("backup rights on: {are_on}");
        test(are_on);
    }
}

#[test]
fn a_folder_that_may_not_be_listed_can_be_used_and_is_held_in_place() {
    with_and_without_backup_rights(use_a_folder_that_may_not_be_listed);
}

fn use_a_folder_that_may_not_be_listed(opens_everything: bool) {
    let f = Fixture::new();
    let (folder, moved) = (f.root.join("folder"), f.root.join("moved"));
    let path = folder.join("file");
    fs::write(&path, "before").unwrap();
    let _call = judged(&f, &path);
    for denied in ["RD", "X"] {
        icacls(&folder, &["/deny", &format!("*S-1-1-0:({denied})")]);
        let is_closed = denied == "RD" && !opens_everything;
        assert_eq!(fs::read_dir(&folder).is_err(), is_closed);
        let result = replace(&path);
        let entry = HeldEntry::of(&path);
        // The folder can't be renamed while it is held, and can afterwards.
        let while_held = fs::rename(&folder, &moved);
        drop(entry);
        let afterwards = fs::rename(&folder, &moved);
        fs::rename(&moved, &folder).unwrap();
        icacls(&folder, &["/remove:d", "*S-1-1-0"]);
        result.unwrap();
        assert!(while_held.is_err(), "{denied}");
        afterwards.unwrap();
    }
}

/// Nothing can hold such a folder in place, so it isn't written to. Whoever may
/// open everything can hold it like any other.
#[test]
fn a_folder_that_grants_neither_listing_nor_passage_is_refused() {
    with_and_without_backup_rights(use_a_folder_that_grants_nothing);
}

fn use_a_folder_that_grants_nothing(opens_everything: bool) {
    let f = Fixture::new();
    let folder = f.root.join("folder");
    let path = folder.join("file");
    let _call = judged(&f, &path);
    icacls(&folder, &["/deny", "*S-1-1-0:(RD,X)"]);
    let result = HeldEntry::of(&path);
    let renamed = fs::rename(&folder, f.root.join("moved"));
    if renamed.is_ok() {
        fs::rename(f.root.join("moved"), &folder).unwrap();
    }
    icacls(&folder, &["/remove:d", "*S-1-1-0"]);
    if opens_everything {
        result.unwrap();
        assert!(renamed.is_err(), "the folder was not held in place");
    } else {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}

fn junction(at: &Path, target: &Path) {
    use std::os::windows::process::CommandExt;
    let output = Command::new("cmd")
        .raw_arg(format!(
            "/D /C mklink /J \"{}\" \"{}\"",
            at.display(),
            target.display()
        ))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn a_junction_is_only_followed_to_a_place_that_the_call_may_write_to() {
    let f = Fixture::new();
    let outside = f.root.with_file_name("outside");
    let inside = f.root.join("folder");
    let way = f.root.join("way");
    for (target, is_open) in [(&outside, false), (&inside, true)] {
        junction(&way, target);
        for path in [way.join("file"), way.join("new/file")] {
            let _call = judged(&f, &path);
            let entry = HeldEntry::with_folders(&path, &mut Vec::new());
            assert_eq!(entry.is_ok(), is_open, "{} {entry:?}", path.display());
        }
        // The same one step below a held folder.
        let _call = judged(&f, &way);
        let below = HeldEntry::of(&way).unwrap().child("file");
        assert_eq!(below.is_ok(), is_open, "{below:?}");
        fs::remove_dir(&way).unwrap();
    }
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(inside.join("new").is_dir());
}

type Handle = *mut std::ffi::c_void;

#[repr(C)]
struct Registration {
    size: u32,
    name: *const u16,
    version: *const u16,
    root_identity: *const std::ffi::c_void,
    root_identity_length: u32,
    file_identity: *const std::ffi::c_void,
    file_identity_length: u32,
    provider: [u8; 16],
}

#[repr(C)]
struct Policies {
    size: u32,
    hydration: [u16; 2],
    population: [u16; 2],
    in_sync: u32,
    hard_link: u32,
    management: u32,
}

type RegisterRoot =
    unsafe extern "system" fn(*const u16, *const Registration, *const Policies, u32) -> i32;
type UnregisterRoot = unsafe extern "system" fn(*const u16) -> i32;
type OpenWithOplock = unsafe extern "system" fn(*const u16, u32, *mut Handle) -> i32;
type ConvertToPlaceholder = unsafe extern "system" fn(
    Handle,
    *const std::ffi::c_void,
    u32,
    u32,
    *mut i64,
    *mut std::ffi::c_void,
) -> i32;
type CloseCloudHandle = unsafe extern "system" fn(Handle);
/// 1 hides from this process that a folder is a cloud folder, 2 shows it.
type SetPlaceholderMode = unsafe extern "system" fn(i8) -> i8;

/// Look up a system function when the test runs. Not every Windows has the
/// cloud functions, and a missing import would stop the whole test program.
///
/// # Safety
/// `F` has to be the type of the function `name`.
unsafe fn function<F: Copy>(library: &str, name: &std::ffi::CStr) -> Option<F> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let library = LoadLibraryW(wide(Path::new(library)).as_ptr());
    if library.is_null() {
        return None;
    }
    let address = GetProcAddress(library, name.as_ptr().cast())?;
    assert_eq!(size_of::<F>(), size_of_val(&address));
    Some(std::mem::transmute_copy(&address))
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// A folder that a program such as OneDrive keeps in the cloud.
#[test]
fn a_cloud_folder_is_an_ordinary_folder() {
    use std::os::windows::fs::MetadataExt;
    let f = Fixture::new();
    let folder = f.root.join("folder");
    let path = folder.join("file");
    fs::write(&path, "before").unwrap();
    let (name, version) = (wide(Path::new("AftTest")), wide(Path::new("1")));
    let registration = Registration {
        size: size_of::<Registration>() as u32,
        name: name.as_ptr(),
        version: version.as_ptr(),
        root_identity: std::ptr::null(),
        root_identity_length: 0,
        file_identity: std::ptr::null(),
        file_identity_length: 0,
        provider: *b"aft-test-cloud-1",
    };
    let policies = Policies {
        size: size_of::<Policies>() as u32,
        hydration: [2, 0],
        population: [3, 0],
        in_sync: 0,
        hard_link: 0,
        management: 0,
    };
    let root = wide(&f.root);
    // SAFETY: the types are those of the documented functions.
    let functions = unsafe {
        (|| {
            Some((
                function::<RegisterRoot>("cldapi.dll", c"CfRegisterSyncRoot")?,
                function::<UnregisterRoot>("cldapi.dll", c"CfUnregisterSyncRoot")?,
                function::<OpenWithOplock>("cldapi.dll", c"CfOpenFileWithOplock")?,
                function::<ConvertToPlaceholder>("cldapi.dll", c"CfConvertToPlaceholder")?,
                function::<CloseCloudHandle>("cldapi.dll", c"CfCloseHandle")?,
                function::<SetPlaceholderMode>(
                    "ntdll.dll",
                    c"RtlSetProcessPlaceholderCompatibilityMode",
                )?,
            ))
        })()
    };
    let Some((register, unregister, open, convert, close, set_mode)) = functions else {
        eprintln!("skipped: this Windows has no cloud folders");
        return;
    };
    // SAFETY: every pointer refers to a value that outlives the calls.
    let mode = unsafe {
        let registered = register(root.as_ptr(), &registration, &policies, 0);
        if registered != 0 {
            eprintln!("skipped: no cloud folders here ({registered:#x})");
            return;
        }
        let mut handle: Handle = std::ptr::null_mut();
        let opened = open(wide(&folder).as_ptr(), 1 | 2, &mut handle);
        assert_eq!(opened, 0, "{opened:#x}");
        let converted = convert(
            handle,
            b"id".as_ptr().cast(),
            2,
            1 | 8,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        close(handle);
        assert_eq!(converted, 0, "{converted:#x}");
        set_mode(2)
    };
    let attributes = fs::symlink_metadata(&folder).unwrap().file_attributes();
    let _call = judged(&f, &path);
    let result = replace(&path);
    // SAFETY: restores what was set above, with the same root.
    unsafe {
        set_mode(mode);
        unregister(root.as_ptr());
    }
    assert_ne!(attributes & 0x400, 0, "the mark has to be visible");
    result.unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"after");
}

/// Drives and network folders where Windows can't give the usual name.
#[test]
fn files_can_be_used_where_windows_gives_no_usual_name() {
    use crate::opened_location::unnamed_for_test::{below, Question};
    for last in [Question::Usual, Question::Device, Question::AsOpened] {
        let f = Fixture::new();
        let _unnamed = below(f._temp.path(), last);
        let path = f.root.join("folder").join("file");
        fs::write(&path, "before").unwrap();
        let _call = judged(&f, &path);
        replace(&path).unwrap();
        assert_eq!(crate::call_places::read(&path).unwrap(), b"after");
        overwrite(&path, b"again").unwrap();
        let file = File::open(&path).unwrap();
        crate::call_places::check_member(&path, &file).unwrap();
        // Windows renames no folder in which a file is open.
        drop(file);
        HeldEntry::with_folders(&f.root.join("new").join("file"), &mut Vec::new()).unwrap();

        // What was refused stays refused: a replaced folder and a second name
        // of a protected file.
        let outside = f.root.with_file_name("outside");
        fs::write(outside.join("file"), "outside").unwrap();
        fs::rename(f.root.join("folder"), f.root.join("kept")).unwrap();
        junction(&f.root.join("folder"), &outside);
        assert!(HeldEntry::for_content(&path).is_err());
        assert!(crate::call_places::read(&path).is_err());
        let file = File::open(&path).unwrap();
        assert!(crate::call_places::check_member(&path, &file).is_err());
        drop(file);
        fs::remove_dir(f.root.join("folder")).unwrap();

        let closed = f.root.with_file_name("closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("secret"), "secret").unwrap();
        crate::opened_floor::register([closed.clone()], []);
        let second = f.root.join("kept").join("second");
        fs::hard_link(closed.join("secret"), &second).unwrap();
        assert!(crate::call_places::read(&second).is_err());
        assert!(HeldEntry::of(&second).unwrap().open(false, true).is_err());
    }
    let f = Fixture::new();
    let _unnamed = below(f._temp.path(), Question::DeviceAsOpened);
    let path = f.root.join("folder").join("file");
    fs::write(&path, "before").unwrap();
    let _call = judged(&f, &path);
    assert!(crate::call_places::read(&path).is_err());
    assert!(HeldEntry::of(&path).is_err());
}

/// A move to another disk copies the file.
#[test]
fn a_copy_takes_only_the_file_that_may_be_read() {
    let f = Fixture::new();
    let closed = f.root.with_file_name("closed-copy");
    fs::create_dir(&closed).unwrap();
    fs::write(closed.join("secret"), "SECRET").unwrap();
    crate::opened_floor::register([closed.clone()], []);
    let (path, copy) = (f.root.join("folder").join("file"), f.root.join("copy"));
    let _call = judged(&f, &path);
    let entry = HeldEntry::of(&path).unwrap();
    let copy = HeldEntry::of(&copy).unwrap();

    fs::write(&path, "text").unwrap();
    entry.copy_to(&copy).unwrap();
    assert_eq!(fs::read(copy.location()).unwrap(), b"text");
    copy.remove_file().unwrap();
    {
        let _source = entry.open_unmovable().unwrap();
        assert!(fs::rename(&path, f.root.join("moved")).is_err());
        assert!(fs::remove_file(&path).is_err() || path.exists());
    }

    fs::remove_file(&path).unwrap();
    fs::hard_link(closed.join("secret"), &path).unwrap();
    assert!(entry.copy_to(&copy).is_err());
    fs::remove_file(&path).unwrap();
    let outside = f.root.with_file_name("outside").join("file");
    fs::write(&outside, "OUTSIDE").unwrap();
    if std::os::windows::fs::symlink_file(&outside, &path).is_ok() {
        assert!(entry.copy_to(&copy).is_err());
    } else {
        eprintln!("skipped: this account can't make links to files");
    }
    assert_eq!(copy.kind().unwrap(), None);
}

/// Paths of more than 260 letters that are not written with `\\?\`.
#[test]
fn a_long_path_can_be_renamed() {
    let f = Fixture::new();
    let mut folder = f.root.clone();
    for _ in 0..8 {
        folder.push("a_folder_name_of_forty_letters_or_so_abcd");
    }
    let (from, to) = (folder.join("readme.txt"), folder.join("README.txt"));
    let _call = judged(&f, &from);
    HeldEntry::create_folders_above(&from).unwrap();
    fs::write(&from, "text").unwrap();
    let middle = folder.join("middle.txt");
    for (from, to) in [(&from, &middle), (&middle, &to)] {
        crate::cross_volume::publish_no_replace(from, to).unwrap();
        assert!(!from.exists());
    }
    assert_eq!(fs::read(&to).unwrap(), b"text");
}

/// Tools and scans also open files in the form that Windows gives resolved
/// paths. They are the same files of the project.
#[test]
fn shared_work_compares_paths_with_the_windows_prefix_too() {
    let f = Fixture::new();
    let outside = f.root.with_file_name("outside");
    let folder = f.root.join("folder");
    for at in [&folder, &outside] {
        fs::write(at.join("file"), "text").unwrap();
    }
    let _work = crate::call_places::project_work(&f.root).enter();
    let names = [folder.join("file"), exact(&folder.join("file"), true)];
    for name in &names {
        assert_eq!(crate::call_places::read(name).unwrap(), b"text");
    }
    fs::rename(&folder, f.root.join("kept")).unwrap();
    junction(&folder, &outside);
    for name in &names {
        assert!(crate::call_places::read(name).is_err(), "{name:?}");
    }
}
