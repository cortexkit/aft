use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::QuestionDiff;
use crate::backup::{BackupEntry, BackupEntryKind, UndoHeads};
use crate::checkpoint::RestorePreviewFile;
use crate::context::AppContext;
use crate::edit::mutation::{RestoreVersion, Version};
use crate::error::AftError;
use crate::protocol::RawRequest;

// Diffing allocates line indexes as well as input strings. Use a separate
// input ceiling so very large saved or current files need only a size summary.
const MAX_SOURCE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Default)]
pub struct HistoryApproval {
    pub(crate) live: Arc<BTreeMap<PathBuf, RestoreVersion>>,
    saved: Arc<BTreeMap<PathBuf, SavedVersion>>,
}

#[derive(PartialEq, Eq)]
struct SavedVersion {
    kind: BackupEntryKind,
    mode: Option<u32>,
    target: Option<PathBuf>,
    linked: Option<PathBuf>,
    renamed: Option<PathBuf>,
    directories: Vec<PathBuf>,
    digest: Option<blake3::Hash>,
}

impl SavedVersion {
    fn read(entry: &BackupEntry) -> Option<Self> {
        Some(Self {
            kind: entry.kind,
            mode: entry.mode,
            target: entry.link_target.clone(),
            linked: entry.link_to.clone(),
            renamed: entry.renamed_to.clone(),
            directories: entry.created_dirs.clone(),
            digest: if entry.kind == BackupEntryKind::Content {
                Some(entry.preview_digest().ok()?)
            } else {
                None
            },
        })
    }
}

impl HistoryApproval {
    pub(crate) fn saved_matches(&self, path: &Path, entry: &BackupEntry) -> bool {
        self.saved
            .get(path)
            .is_none_or(|old| SavedVersion::read(entry).as_ref() == Some(old))
    }

    pub(crate) fn check_live(&self) -> Result<(), AftError> {
        self.live
            .iter()
            .try_for_each(|(path, version)| version.check(path))
    }
}

enum Contents {
    Missing,
    Bytes(Arc<[u8]>),
    Unsampled(u64),
    Link(PathBuf),
    Directory,
    HardLink(PathBuf),
    Unavailable,
}

pub(crate) fn undo(
    req: &RawRequest,
    ctx: &AppContext,
    heads: &UndoHeads,
    result: &mut serde_json::Value,
) -> HistoryApproval {
    let mut diff = QuestionDiff::default();
    let mut approval = HistoryApproval::default();
    let mut complete = true;
    for (path, id) in &heads.files {
        let Some((before, live)) = current(req, ctx, path, diff.has_room()) else {
            complete = false;
            continue;
        };
        Arc::get_mut(&mut approval.live)
            .unwrap()
            .insert(path.clone(), live);
        if !diff.has_room() {
            // The selected backup IDs still cover the files past the limit.
            // There is no reason to open those backups for a diff we won't show.
            diff.omit_file();
            continue;
        }
        if matches!(before, Contents::Unavailable) {
            complete = false;
            continue;
        }
        let entry = ctx
            .backup()
            .lock()
            .try_history(req.session(), path)
            .ok()
            .and_then(|mut stack| stack.pop())
            .filter(|entry| &entry.backup_id == id);
        let version = entry.as_ref().and_then(SavedVersion::read);
        let (Some(entry), Some(version)) = (entry, version) else {
            complete = false;
            continue;
        };
        let sample = diff.has_room() && matches!(before, Contents::Bytes(_) | Contents::Missing);
        let after = saved_contents(&entry, &version, sample);
        let live_path = crate::backup::keys::path_on_disk(path);
        complete &=
            after.is_some_and(|after| render(ctx, &mut diff, &live_path, path, &before, &after));
        Arc::get_mut(&mut approval.saved)
            .unwrap()
            .insert(path.clone(), version);
    }
    if complete {
        result["preview_diff"] = diff.finish().into();
    }
    approval
}

fn saved_contents(entry: &BackupEntry, version: &SavedVersion, sample: bool) -> Option<Contents> {
    Some(match entry.kind {
        BackupEntryKind::Content => {
            let bytes = if sample {
                entry.preview_bytes(MAX_SOURCE_BYTES).ok()?
            } else {
                None
            };
            if let Some(bytes) = bytes {
                if version.digest != Some(blake3::hash(&bytes)) {
                    return None;
                }
                Contents::Bytes(bytes)
            } else {
                Contents::Unsampled(entry.content_size())
            }
        }
        BackupEntryKind::Tombstone => Contents::Missing,
        BackupEntryKind::Symlink => Contents::Link(entry.link_target.clone()?),
        BackupEntryKind::Directory => Contents::Directory,
        BackupEntryKind::HardLink => Contents::HardLink(entry.link_to.clone()?),
    })
}

pub(crate) fn restore(
    req: &RawRequest,
    ctx: &AppContext,
    paths: &[PathBuf],
    saved: Vec<RestorePreviewFile>,
    result: &mut serde_json::Value,
) -> HistoryApproval {
    let mut diff = QuestionDiff::default();
    let mut approval = HistoryApproval::default();
    let mut complete = true;
    for (path, saved) in paths.iter().zip(saved) {
        let Some((before, live)) = current(req, ctx, path, diff.has_room()) else {
            complete = false;
            continue;
        };
        let after = match saved {
            RestorePreviewFile::Contents(bytes) if bytes.len() as u64 <= MAX_SOURCE_BYTES => {
                Contents::Bytes(bytes)
            }
            RestorePreviewFile::Contents(bytes) => Contents::Unsampled(bytes.len() as u64),
            RestorePreviewFile::Symlink(target) => Contents::Link(target),
        };
        complete &= render(ctx, &mut diff, path, path, &before, &after);
        Arc::get_mut(&mut approval.live)
            .unwrap()
            .insert(path.clone(), live);
    }
    if complete {
        result["preview_diff"] = diff.finish().into();
    }
    approval
}

fn current(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    sample: bool,
) -> Option<(Contents, RestoreVersion)> {
    let read =
        sample.then(|| ctx.validate_read_path_without_approval(&req.id, req.session(), path));
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let contents = if read.as_ref().is_some_and(|result| {
                result
                    .as_ref()
                    .is_err_and(|error| error.data["code"] != "path_not_found")
            }) {
                Contents::Unavailable
            } else {
                Contents::Missing
            };
            return Some((
                contents,
                RestoreVersion::Entry(Version::missing(path), None),
            ));
        }
        Err(_) => return None,
    };
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        let contents = if read.as_ref().is_some_and(Result::is_err) {
            Contents::Unavailable
        } else {
            Contents::Link(target.clone())
        };
        return Some((contents, RestoreVersion::Link(target)));
    }
    let version = Version::without_content(path);
    if metadata.is_dir() {
        return Some((Contents::Directory, RestoreVersion::Entry(version, None)));
    }
    if !metadata.is_file() {
        return None;
    }
    let len = metadata.len();
    if read.as_ref().is_some_and(Result::is_err) {
        return Some((Contents::Unavailable, RestoreVersion::Entry(version, None)));
    }
    if !sample || len > MAX_SOURCE_BYTES {
        return Some((
            Contents::Unsampled(len),
            RestoreVersion::Entry(version, None),
        ));
    }
    let Some(Ok(checked)) = read else {
        return Some((Contents::Unavailable, RestoreVersion::Entry(version, None)));
    };
    let bytes = crate::bounded_io::run(&checked, None, |checked| {
        let file = aft_base::bounded_io::open_observed_content_file(&checked)?;
        let mut bytes = Vec::new();
        file.take(MAX_SOURCE_BYTES + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    })
    .ok()?;
    if bytes.len() as u64 != len || bytes.len() as u64 > MAX_SOURCE_BYTES {
        return None;
    }
    let observed = RestoreVersion::Entry(version, Some(blake3::hash(&bytes)));
    observed.check(path).ok()?;
    Some((Contents::Bytes(bytes.into()), observed))
}

fn render(
    ctx: &AppContext,
    diff: &mut QuestionDiff,
    old: &Path,
    new: &Path,
    before: &Contents,
    after: &Contents,
) -> bool {
    if !diff.has_room() {
        diff.omit_file();
        return true;
    }
    if matches!(before, Contents::Unavailable) {
        return false;
    }
    let bytes = |contents: &Contents| match contents {
        Contents::Missing => Some(None),
        Contents::Bytes(bytes) => Some(Some(bytes.clone())),
        _ => None,
    };
    if let (Some(before), Some(after)) = (bytes(before), bytes(after)) {
        let document_text = |path, bytes: Option<&[u8]>| match bytes {
            None => Ok((None, false)),
            Some(bytes) => match aft_documents::Format::detect(
                path,
                &bytes[..bytes.len().min(aft_documents::HEAD_BYTES)],
            ) {
                Some(format @ (aft_documents::Format::Word | aft_documents::Format::Excel)) => {
                    let input = crate::commands::document::Input {
                        format,
                        bytes: bytes.to_vec(),
                        size: bytes.len() as u64,
                        oversized: false,
                    };
                    crate::commands::edit_target::load(ctx, input)
                        .map(|doc| (Some(doc.text.as_bytes().to_vec()), true))
                }
                _ => Ok((Some(bytes.to_vec()), false)),
            },
        };
        let (Ok((before, before_doc)), Ok((after, after_doc))) = (
            document_text(old, before.as_deref()),
            document_text(new, after.as_deref()),
        ) else {
            return false;
        };
        diff.bytes(
            old,
            new,
            before.as_deref(),
            after.as_deref(),
            before_doc || after_doc,
        );
    } else {
        let summary = |contents: &Contents| match contents {
            Contents::Missing => String::new(),
            Contents::Bytes(bytes) => format!("File ({} bytes)\n", bytes.len()),
            Contents::Unsampled(size) => format!("File ({size} bytes; contents not shown)\n"),
            Contents::Link(target) => format!("Symbolic link to {}\n", target.display()),
            Contents::Directory => "Directory\n".into(),
            Contents::HardLink(target) => format!("Hard link to {}\n", target.display()),
            Contents::Unavailable => unreachable!("checked before rendering"),
        };
        let from = if matches!(before, Contents::Missing) {
            "/dev/null".into()
        } else {
            old.to_string_lossy()
        };
        let to = if matches!(after, Contents::Missing) {
            "/dev/null".into()
        } else {
            new.to_string_lossy()
        };
        diff.text(
            &new.to_string_lossy(),
            &from,
            &to,
            &summary(before),
            &summary(after),
        );
    }
    true
}
