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

#[cfg(windows)]
#[test]
fn grammar_refuses_publication_in_linked_folder_on_windows() {
    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let (manifest, bytes) = artifact();

    assert!(storage.publish(&manifest, &bytes).is_err());
    assert!(std::fs::read_dir(target).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn grammar_publishes_to_an_owned_private_link_target() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (manifest, bytes) = artifact();

    assert_eq!(storage.publish(&manifest, &bytes).unwrap(), bytes);
    assert_eq!(storage.read(&manifest).unwrap(), Some(bytes.clone()));
    assert_eq!(std::fs::read(target.join(artifact_name(&manifest))).unwrap(), bytes);
    assert!(std::fs::symlink_metadata(storage.folder()).unwrap().is_symlink());
}

#[cfg(unix)]
#[test]
fn grammar_refuses_group_or_other_writable_link_target() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let (manifest, bytes) = artifact();
    for mode in [0o720, 0o702] {
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
        let error = storage.publish(&manifest, &bytes).unwrap_err();
        assert!(error.to_string().contains("writable by group or others"), "{mode:o}: {error}");
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
    }
    std::fs::write(target.join(artifact_name(&manifest)), &bytes).unwrap();
    assert_eq!(storage.read(&manifest).unwrap(), Some(bytes));
}

#[cfg(unix)]
#[test]
fn grammar_refuses_a_link_in_the_target_path() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    std::fs::create_dir(target.join("child")).unwrap();
    symlink("offline", root.path().join("alias")).unwrap();
    let (manifest, bytes) = artifact();

    for destination in ["../alias", "../alias/child", "../alias/../offline"] {
        std::fs::remove_file(storage.folder()).unwrap();
        symlink(destination, storage.folder()).unwrap();
        let error = storage.publish(&manifest, &bytes).unwrap_err();
        assert!(error.to_string().contains("without following links"), "{destination}: {error}");
    }
    assert!(!target.join(artifact_name(&manifest)).exists());
    assert!(std::fs::read_dir(target.join("child")).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn grammar_refuses_to_create_a_folder_below_a_linked_parent() {
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&outside, &alias).unwrap();
    let storage = Storage {
        root: alias.join("cache"),
        fault: StorageFault::None,
    };
    let (manifest, bytes) = artifact();

    assert!(storage.publish(&manifest, &bytes).is_err());
    assert!(std::fs::read_dir(outside).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn grammar_linked_publication_discards_only_its_faulted_staging_file() {
    let (manifest, bytes) = artifact();
    for (fault, reason) in [
        (StorageFault::Write, "injected grammar write failure"),
        (StorageFault::Publish, "injected grammar publication failure"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (mut storage, target) = linked_storage(root.path());
        storage.fault = fault;
        let dest = artifact_name(&manifest);
        let stale_temp = format!(".{}.{}.{}.tmp", manifest.sha256, std::process::id(), "0".repeat(32));
        std::fs::write(target.join(&dest), &bytes).unwrap();
        std::fs::write(target.join(&stale_temp), b"keep this file").unwrap();

        assert_eq!(storage.publish(&manifest, &bytes).unwrap_err().to_string(), reason);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 2);
        assert_eq!(std::fs::read(target.join(dest)).unwrap(), bytes);
        assert_eq!(std::fs::read(target.join(stale_temp)).unwrap(), b"keep this file");
    }
}

#[cfg(unix)]
#[test]
fn grammar_linked_publication_preserves_a_colliding_staging_file() {
    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let (manifest, bytes) = artifact();
    let error = crate::pinned_dir::with_openat_file_hook(
        Box::new(move |_, name, flags| {
            if flags & libc::O_EXCL != 0 {
                std::fs::write(target.join(name), b"other writer").unwrap();
            }
            None
        }),
        || storage.publish(&manifest, &bytes).unwrap_err(),
    );

    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    let names = std::fs::read_dir(storage.folder()).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(std::fs::read(names[0].path()).unwrap(), b"other writer");
}

#[cfg(unix)]
#[test]
fn grammar_linked_publication_keeps_the_pinned_target_after_retargeting() {
    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    let replacement = root.path().join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    let link = storage.folder();
    let (manifest, bytes) = artifact();

    let stored = crate::pinned_dir::with_openat_file_hook(
        Box::new(move |_, _, flags| {
            if flags & libc::O_EXCL != 0 {
                std::fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink("../replacement", &link).unwrap();
            }
            None
        }),
        || storage.publish(&manifest, &bytes).unwrap(),
    );

    assert_eq!(stored, bytes);
    assert_eq!(std::fs::read(target.join(artifact_name(&manifest))).unwrap(), bytes);
    assert!(std::fs::read_dir(replacement).unwrap().next().is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn grammar_refuses_a_link_target_with_a_macos_extended_acl() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let (storage, target) = linked_storage(root.path());
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow add_file"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(output.status.success(), "chmod +a: {output:?}");
    assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o700);

    let (manifest, bytes) = artifact();
    let error = storage.publish(&manifest, &bytes).unwrap_err();
    assert!(error.to_string().contains("target directory has an extended ACL"), "{error}");
    assert!(std::fs::read_dir(target).unwrap().next().is_none());
}
