use super::*;
use std::path::Path;

/// Publication checks only the artifact's size and hash against its manifest,
/// so a synthetic artifact keeps this published crate free of workspace
/// fixtures from other crates.
fn artifact() -> (GrammarManifest, Vec<u8>) {
    let bytes = b"\0asm synthetic grammar artifact".to_vec();
    let mut manifest = super::super::manifest("luau").unwrap().clone();
    manifest.size = bytes.len() as u64;
    manifest.sha256 = format!("{:x}", Sha256::digest(&bytes));
    (manifest, bytes)
}

#[test]
#[cfg(target_os = "linux")]
fn review_gpt10_opus9_grammar_publication_writes_one_staged_file() {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let (manifest, wasm) = artifact();
    let root = tempfile::tempdir().unwrap();
    let storage = Storage {
        root: root.path().into(),
        fault: StorageFault::None,
    };
    storage.publication_directory().unwrap();
    let folder = CString::new(storage.folder().as_os_str().as_bytes()).unwrap();
    // Read the kernel's queued directory events after synchronous publication.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    let mut events = unsafe { std::fs::File::from_raw_fd(fd) };
    let watch = unsafe {
        libc::inotify_add_watch(events.as_raw_fd(), folder.as_ptr(), libc::IN_MODIFY | libc::IN_MOVED_FROM)
    };
    assert!(watch >= 0, "{}", io::Error::last_os_error());
    assert_eq!(storage.publish(&manifest, &wasm).unwrap(), wasm);
    let mut modified = std::collections::BTreeSet::new();
    let mut renamed = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let size = match events.read(&mut buffer) {
            Ok(size) => size,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("reading inotify events: {error}"),
        };
        let mut offset = 0;
        while offset < size {
            let header = std::mem::size_of::<libc::inotify_event>();
            assert!(size - offset >= header);
            let event = unsafe { buffer.as_ptr().add(offset).cast::<libc::inotify_event>().read_unaligned() };
            offset += header;
            let name = &buffer[offset..offset + event.len as usize];
            offset += name.len();
            assert_eq!(event.mask & libc::IN_Q_OVERFLOW, 0);
            if event.mask & libc::IN_MODIFY != 0 {
                modified.insert(name.to_vec());
            }
            if event.mask & libc::IN_MOVED_FROM != 0 {
                renamed.push(name.to_vec());
            }
        }
    }
    eprintln!("{} written staging files, {} renamed", modified.len(), renamed.len());
    assert_eq!(modified.len(), 1);
    assert_eq!(renamed.len(), 1);
    assert!(modified.contains(&renamed[0]));
}

#[test]
fn review_gpt10_opus9_grammar_publication_discards_faulted_staging_file() {
    let (manifest, wasm) = artifact();
    for fault in [StorageFault::Write, StorageFault::Publish] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage {
            root: root.path().into(),
            fault,
        };
        assert!(storage.publish(&manifest, &wasm).is_err(), "{fault:?}");
        assert!(std::fs::read_dir(storage.folder()).unwrap().next().is_none());
    }
}

fn linked_storage(root: &Path) -> (Storage, PathBuf) {
    let storage = Storage {
        root: root.join("cache"),
        fault: StorageFault::None,
    };
    let target = root.join("offline");
    std::fs::create_dir(&storage.root).unwrap();
    std::fs::create_dir(&target).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../offline", storage.folder()).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(storage.folder())
            .arg(&target)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink /J: {output:?}");
    }
    (storage, target)
}

#[test]
fn grammar_reads_verified_artifact_in_linked_folder() {
    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let (manifest, bytes) = artifact();
    std::fs::write(target.join(artifact_name(&manifest)), &bytes).unwrap();

    assert_eq!(storage.read(&manifest).unwrap(), Some(bytes));
}

#[test]
fn grammar_rejects_wrong_hash_in_linked_folder() {
    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let (manifest, mut bytes) = artifact();
    bytes[0] ^= 1;
    std::fs::write(target.join(artifact_name(&manifest)), bytes).unwrap();

    assert_eq!(storage.read(&manifest).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn grammar_refuses_linked_artifact_in_real_folder() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage {
        root: root.path().into(),
        fault: StorageFault::None,
    };
    let (manifest, bytes) = artifact();
    let target = root.path().join("verified.wasm");
    std::fs::write(&target, bytes).unwrap();
    std::fs::create_dir(storage.folder()).unwrap();
    std::os::unix::fs::symlink(target, stored_path(&storage.root, &manifest)).unwrap();

    assert_eq!(storage.read(&manifest).unwrap(), None);
}

#[test]
fn grammar_refuses_publication_in_linked_folder() {
    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let (manifest, bytes) = artifact();

    assert!(storage.publish(&manifest, &bytes).is_err());
    assert!(std::fs::read_dir(target).unwrap().next().is_none());
}
