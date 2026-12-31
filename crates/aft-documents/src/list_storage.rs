//! Physical storage and cleanup for the opaque per-root lists owned by the index.

use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use aft_base::atomic_replace::{atomic_replace_with_hooks, NoReplaceHooks, ReplaceSync};
use aft_base::cache_location::{pin_cache_child_directory, refuse_durable_cache_write};
use aft_base::pinned_dir::PinnedDir;
use aft_base::private_storage;
use aft_store::Digest128;

// 0.87.0 wrote format 1 with ASCII-only folding. Each reader rejects the
// other's header before it can use a filter with incompatible word spellings.
const MAGIC: &[u8] = b"AFT Document List 2\n";
const MAX_BYTES: u64 = 128 << 20;
const MAX_ROOT_BYTES: u64 = 64 << 10;

fn name(root: &Path) -> String {
    Digest128::of(root.as_os_str().as_encoded_bytes()).to_string()
}

fn read_root(input: &mut impl BufRead) -> io::Result<PathBuf> {
    let mut magic = [0; MAGIC.len()];
    input.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(io::Error::other("unrecognized document list"));
    }
    let mut root = Vec::new();
    input.take(MAX_ROOT_BYTES).read_until(b'\n', &mut root)?;
    if root.last() != Some(&b'\n') {
        return Err(io::Error::other("missing document list root"));
    }
    Ok(serde_json::from_slice(&root)?)
}

pub fn load(cache: &Path, root: &Path) -> Option<Vec<u8>> {
    let dir = pin_cache_child_directory(&cache.join("documents/lists")).ok()?;
    let file = dir.open_file(OsStr::new(&name(root)), false).ok()?;
    if file.metadata().ok()?.len() > MAX_BYTES {
        return None;
    }
    let mut input = BufReader::new(file.take(MAX_BYTES + 1));
    if read_root(&mut input).ok()? != root {
        return None;
    }
    let mut digest = [0; Digest128::LEN];
    input.read_exact(&mut digest).ok()?;
    let mut payload = Vec::new();
    input.read_to_end(&mut payload).ok()?;
    (input.get_ref().limit() > 0 && Digest128::of(&payload).as_bytes() == &digest)
        .then_some(payload)
}

pub fn publish(cache: &Path, root: &Path, payload: &[u8]) -> io::Result<()> {
    let mut bytes = MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, root)?;
    bytes.push(b'\n');
    if (bytes.len() - MAGIC.len()) as u64 > MAX_ROOT_BYTES
        || (bytes.len() + Digest128::LEN + payload.len()) as u64 > MAX_BYTES
    {
        return Err(io::Error::other("document list exceeds its storage limit"));
    }
    bytes.extend(Digest128::of(payload).as_bytes());
    bytes.extend(payload);
    let dir = cache.join("documents/lists");
    refuse_durable_cache_write(&dir)?;
    private_storage::create_dir_all(&dir)?;
    let dir = pin_cache_child_directory(&dir)?;
    atomic_replace_with_hooks(
        &dir,
        OsStr::new(&name(root)),
        &bytes,
        ReplaceSync::None,
        &mut NoReplaceHooks,
    )
}

pub(crate) fn remove_missing_roots(documents: &PinnedDir) {
    let Ok(lists) = documents.open_dir_at(OsStr::new("lists")) else {
        return;
    };
    let Ok(files) = lists.list_names() else {
        return;
    };
    for file in files {
        let Some(key) = file.to_str().and_then(Digest128::from_hex) else {
            continue;
        };
        let Ok(input) = lists.open_file(&file, false) else {
            continue;
        };
        let Ok(root) = read_root(&mut BufReader::new(input)) else {
            continue;
        };
        if root.is_absolute()
            && Digest128::of(root.as_os_str().as_encoded_bytes()) == key
            && std::fs::metadata(root).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            let _ = lists.remove_file(&file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_list_does_not_read_0870s_unfolded_filter_or_share_its_header() {
        // Captured with the 0.87.0 writer after indexing a line
        // containing Kündigung and Straße with its ASCII-only filter.
        const OLD: &[u8] = include_bytes!("../tests/files/document-list-0.87.0.bin");
        const OLD_MAGIC: &[u8] = b"AFT Document List 1\n";
        let frame = OLD.strip_prefix(OLD_MAGIC).unwrap();
        let newline = frame.iter().position(|&byte| byte == b'\n').unwrap();
        let root: PathBuf = serde_json::from_slice(&frame[..newline]).unwrap();
        let payload = &frame[newline + 1 + Digest128::LEN..];
        let list: serde_json::Value = serde_json::from_slice(payload).unwrap();
        let old_identity = &list["entries"]["lease.docx"]["identity"]["Document"];
        assert!(old_identity["trigrams"].is_string());
        assert!(old_identity.get("passage_totals").is_none());

        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("documents/lists");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(name(&root));
        std::fs::write(&path, OLD).unwrap();
        assert!(load(temp.path(), &root).is_none());

        let current = br#"{"entries":{}}"#;
        publish(temp.path(), &root, current).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"AFT Document List 2\n"));
        // The 0.87.0 reader checks the old prefix before checking the root or
        // any entry, so the new list is as unusable to it as an absent list.
        assert!(!bytes.starts_with(OLD_MAGIC));
        assert_eq!(
            load(temp.path(), &root).as_deref(),
            Some(current.as_slice())
        );
    }
}
