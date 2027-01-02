//! Carry a preview's observed file into a later, independently scheduled write.

use crate::edit::{mutation::Version, EditObservation};
use crate::protocol::Response;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt::{self, Write},
    path::{Path, PathBuf},
};

pub(super) mod history;
pub use history::HistoryApproval;

const DIFF_LIMIT: usize = 256 * 1024;
// Leave space for the marker, including the decimal file count. Appending it
// must not cut a preceding file that the omitted count did not include.
const DIFF_MARK_SPACE: usize = 80;
pub const STALE_APPROVAL: &str = "personal_approval_stale";

#[derive(Clone)]
pub struct NamedTarget {
    pub written: PathBuf,
    pub operation_path: PathBuf,
    pub resolved: PathBuf,
}

#[derive(Clone)]
pub enum Baseline {
    Files {
        versions: BTreeMap<PathBuf, Version>,
        named_paths: Vec<NamedTarget>,
        planned_content: Option<Vec<blake3::Hash>>,
    },
    Paths(Vec<PathBuf>),
    Delete(super::delete_file::DeleteApproval),
    Undo(Vec<PathBuf>, UndoSelection, HistoryApproval),
    Restore(
        Vec<PathBuf>,
        crate::checkpoint::CheckpointApproval,
        HistoryApproval,
    ),
    Comment(String, String),
}

#[derive(Clone)]
pub enum UndoSelection {
    Backups(crate::backup::UndoHeads),
    Skipped(u128),
}

enum Stage {
    Preview(Option<Baseline>),
    Approved(Baseline),
}

thread_local! {
    static STAGE: RefCell<Option<Stage>> = const { RefCell::new(None) };
}

struct Restore(Option<Stage>);

impl Drop for Restore {
    fn drop(&mut self) {
        STAGE.replace(self.0.take());
    }
}

pub fn capture<T>(run: impl FnOnce() -> T) -> (T, Option<Baseline>) {
    let _restore = Restore(STAGE.replace(Some(Stage::Preview(None))));
    let result = run();
    let Some(Stage::Preview(baseline)) = STAGE.take() else {
        unreachable!()
    };
    (result, baseline)
}

pub fn approved<T>(baseline: Baseline, run: impl FnOnce() -> T) -> T {
    let _restore = Restore(STAGE.replace(Some(Stage::Approved(baseline))));
    run()
}

impl Baseline {
    pub fn paths(&self) -> Vec<&Path> {
        match self {
            Self::Files { versions, .. } => versions.keys().map(PathBuf::as_path).collect(),
            Self::Paths(paths) | Self::Undo(paths, _, _) | Self::Restore(paths, _, _) => {
                paths.iter().map(PathBuf::as_path).collect()
            }
            Self::Delete(_) | Self::Comment(_, _) => Vec::new(),
        }
    }

    pub fn named_paths(&self) -> &[NamedTarget] {
        match self {
            Self::Files { named_paths, .. } => named_paths,
            _ => &[],
        }
    }
}

pub(super) fn record_history(baseline: Baseline) {
    STAGE.with_borrow_mut(|stage| {
        if let Some(Stage::Preview(saved)) = stage {
            *saved = Some(baseline);
        }
    });
}

pub(super) fn approved_undo() -> Option<(UndoSelection, HistoryApproval)> {
    STAGE.with_borrow(|stage| match stage {
        Some(Stage::Approved(Baseline::Undo(_, selection, approval))) => {
            Some((selection.clone(), approval.clone()))
        }
        _ => None,
    })
}

pub(super) fn approved_restore() -> Option<(
    Vec<PathBuf>,
    crate::checkpoint::CheckpointApproval,
    HistoryApproval,
)> {
    STAGE.with_borrow(|stage| match stage {
        Some(Stage::Approved(Baseline::Restore(paths, checkpoint, approval))) => {
            Some((paths.clone(), checkpoint.clone(), approval.clone()))
        }
        _ => None,
    })
}

pub(super) fn approved_delete() -> Option<super::delete_file::DeleteApproval> {
    STAGE.with_borrow(|stage| match stage {
        Some(Stage::Approved(Baseline::Delete(approval))) => Some(approval.clone()),
        _ => None,
    })
}

pub(super) fn comment(request_id: &str, address: &str, body: &str) -> Result<(), Response> {
    STAGE.with_borrow_mut(|stage| match stage {
        Some(Stage::Preview(saved)) => {
            *saved = Some(Baseline::Comment(address.into(), body.into()));
            Ok(())
        }
        Some(Stage::Approved(Baseline::Comment(approved_address, approved_body)))
            if approved_address == address && approved_body == body =>
        {
            Ok(())
        }
        Some(Stage::Approved(_)) => Err(stale(request_id)),
        None => Ok(()),
    })
}

/// Compare the file the handler actually opened, not a separate read before
/// dispatch. The handler's existing guarded write checks that same observation.
pub(super) fn observe(
    request_id: &str,
    path: &Path,
    observed: &EditObservation,
) -> Result<(), Response> {
    versions(request_id, [(path, observed.seen())])
}

/// Keep both spellings used by a preview without changing the identity checked
/// by the write. Record one pair for each named target, including repeated aliases.
pub(super) fn remember_targets<'a>(targets: impl IntoIterator<Item = (&'a Path, &'a Path)>) {
    STAGE.with_borrow_mut(|stage| {
        if let Some(Stage::Preview(Some(Baseline::Files { named_paths, .. }))) = stage {
            let places = aft_base::call_places::current();
            named_paths.extend(targets.into_iter().map(|(named, path)| {
                // Unrestricted tools can hold and open a checked file under
                // its original spelling. Use the location the policy judged,
                // not that spelling, for the second host rule check.
                let resolved = places
                    .as_ref()
                    .and_then(|places| {
                        places
                            .content_target(path)
                            .or_else(|| places.content_target(named))
                    })
                    .unwrap_or_else(|| path.to_path_buf());
                NamedTarget {
                    written: named.into(),
                    operation_path: path.into(),
                    resolved,
                }
            }));
        }
    });
}

pub(super) fn active() -> bool {
    STAGE.with_borrow(Option::is_some)
}

pub(super) fn previewing() -> bool {
    STAGE.with_borrow(|stage| matches!(stage, Some(Stage::Preview(_))))
}

/// A patch can paste text that an earlier edit copied into the session. That
/// text may change while the question is open even if the files do not.
pub(super) fn planned_content(
    request_id: &str,
    content: Vec<blake3::Hash>,
) -> Result<(), Response> {
    STAGE.with_borrow_mut(|stage| match stage {
        Some(Stage::Preview(Some(Baseline::Files {
            planned_content, ..
        }))) => {
            *planned_content = Some(content);
            Ok(())
        }
        Some(Stage::Approved(Baseline::Files {
            planned_content: Some(expected),
            ..
        })) if expected == &content => Ok(()),
        Some(_) => Err(stale(request_id)),
        None => Ok(()),
    })
}

/// Capture or compare all the file observations made by one edit plan before
/// it touches any file. The writer still checks the same versions under lock.
pub(super) fn versions<'a>(
    request_id: &str,
    versions: impl IntoIterator<Item = (&'a Path, &'a Version)>,
) -> Result<(), Response> {
    STAGE.with_borrow_mut(|stage| {
        let files = || {
            versions
                .into_iter()
                .map(|(path, version)| (path.to_owned(), version.clone()))
                .collect()
        };
        match stage {
            Some(Stage::Preview(saved)) => {
                *saved = Some(Baseline::Files {
                    versions: files(),
                    named_paths: Vec::new(),
                    planned_content: None,
                });
                Ok(())
            }
            Some(Stage::Approved(Baseline::Files {
                versions: approved, ..
            })) if *approved == files() => Ok(()),
            Some(Stage::Approved(_)) => Err(stale(request_id)),
            None => Ok(()),
        }
    })
}

pub(super) fn check_paths(
    request_id: &str,
    paths: impl IntoIterator<Item = PathBuf>,
) -> Result<(), Response> {
    STAGE.with_borrow(|stage| match stage {
        Some(Stage::Approved(Baseline::Paths(approved))) => {
            let mut observed = paths.into_iter().collect::<Vec<_>>();
            observed.sort();
            observed.dedup();
            if *approved == observed {
                Ok(())
            } else {
                Err(stale(request_id))
            }
        }
        Some(Stage::Approved(_)) => Err(stale(request_id)),
        _ => Ok(()),
    })
}

pub(super) fn stale(request_id: &str) -> Response {
    Response::error(
        request_id,
        STALE_APPROVAL,
        "The change no longer matches the permission preview.",
    )
}

pub(super) fn attach_preview_diff(
    result: &mut serde_json::Value,
    params: &serde_json::Value,
    file: &str,
    before: &str,
    after: &str,
) {
    if !previewing() {
        crate::edit::attach_preview_diff(result, params, file, before, after);
        return;
    }
    let mut diff = QuestionDiff::default();
    diff.text(file, file, file, before, after);
    result["preview_diff"] = diff.finish().into();
}

/// A question carries one copy of the diff. Keep its prefix rather than using
/// the smaller all-or-nothing budget for agent-facing preview responses.
#[derive(Default)]
pub(super) struct QuestionDiff {
    prefix: DiffPrefix,
    omitted: usize,
}

impl QuestionDiff {
    pub(super) fn has_room(&self) -> bool {
        self.omitted == 0
    }

    pub(super) fn omit_file(&mut self) {
        self.omitted += 1;
    }

    pub(super) fn text(&mut self, file: &str, old: &str, new: &str, before: &str, after: &str) {
        self.file(|sink| {
            write!(
                sink,
                "Index: {file}\n===================================================================\n"
            )?;
            if before == after {
                writeln!(sink, "--- {old}\n+++ {new}")
            } else {
                write!(
                    sink,
                    "{}",
                    crate::edit::construct_diff(before, after)
                        .unified_diff()
                        .header(old, new)
                )
            }
        });
    }

    pub(super) fn bytes(
        &mut self,
        old: &Path,
        new: &Path,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        document_text: bool,
    ) {
        let file = if after.is_some() { new } else { old }.to_string_lossy();
        let old_name = old.to_string_lossy();
        let new_name = new.to_string_lossy();
        let old: &str = if before.is_some() {
            &old_name
        } else {
            "/dev/null"
        };
        let new: &str = if after.is_some() {
            &new_name
        } else {
            "/dev/null"
        };
        let (left, right) = (before.unwrap_or_default(), after.unwrap_or_default());
        if document_text
            || (crate::edit::text_target::require_text(Path::new(old), left).is_ok()
                && crate::edit::text_target::require_text(Path::new(new), right).is_ok())
        {
            if let (Ok(left), Ok(right)) = (std::str::from_utf8(left), std::str::from_utf8(right)) {
                self.text(&file, old, new, left, right);
                return;
            }
        }
        self.binary(
            old,
            new,
            before.map(|b| b.len() as u64),
            after.map(|b| b.len() as u64),
        );
    }

    pub(super) fn binary(&mut self, old: &str, new: &str, before: Option<u64>, after: Option<u64>) {
        self.file(|sink| {
            writeln!(sink, "--- {old}\n+++ {new}")?;
            match (before, after) {
                (Some(before), Some(after)) => {
                    writeln!(sink, "Binary file ({before} bytes → {after} bytes)")
                }
                (Some(size), None) => writeln!(sink, "Binary file deleted ({size} bytes)"),
                (None, Some(size)) => writeln!(sink, "Binary file added ({size} bytes)"),
                (None, None) => Ok(()),
            }
        });
    }

    pub(super) fn file(&mut self, render: impl FnOnce(&mut dyn Write) -> fmt::Result) {
        if self.omitted != 0
            || (!self.prefix.0.is_empty() && self.prefix.write_char('\n').is_err())
            || render(&mut self.prefix).is_err()
        {
            self.omitted += 1;
        }
    }

    pub(super) fn finish(mut self) -> String {
        if self.omitted != 0 {
            let count = self.omitted;
            let noun = if count == 1 { "file" } else { "files" };
            let mark = format!("\n... {count} {noun} not shown in full (diff truncated)");
            self.prefix.0.push_str(&mark);
        }
        self.prefix.0
    }
}

#[derive(Default)]
struct DiffPrefix(String);

impl fmt::Write for DiffPrefix {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let remaining = DIFF_LIMIT - DIFF_MARK_SPACE - self.0.len();
        if text.len() <= remaining {
            self.0.push_str(text);
            Ok(())
        } else {
            self.0
                .push_str(&text[..text.floor_char_boundary(remaining)]);
            Err(fmt::Error)
        }
    }
}
