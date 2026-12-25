//! Where `cd` and `pushd` go when bash can't enter the shortened folder.
//!
//! Bash shortens the operand as text first: with `out -> /usr/lib`,
//! `cd out/../share` means the project's own `share`. When it can't enter
//! that folder, it takes the operand as written, follows the link and ends
//! in `/usr/share`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::{
    cd_joined, cd_operands, cd_physical, cd_words, expanded_text, known_start, path_args,
    push_external_path, pushd_directory_word, resolve_physical, searches_cdpath,
    unreadable_paths::KnownVars, CdWord, Part, PermissionAsk, ProcessPath,
};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::{decode_literal_prefix, decode_literal_word};

/// Whether the shell can enter the folder `folder` now. A folder can exist
/// and still refuse this; looking up `.` in it needs the same right. Any
/// other error counts as a refusal, so that the scan does not rely on it.
pub(super) fn can_enter(folder: &Path) -> bool {
    std::fs::metadata(folder.join(".")).is_ok_and(|metadata| metadata.is_dir())
}

/// Whether something is at `folder` that the shell can't enter now.
fn refuses_entry(folder: &Path) -> bool {
    match std::fs::metadata(folder.join(".")) {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether the command `head` with its words `parts` sets who may enter a
/// folder: `chmod` and its kin, or `mkdir` and `install` with a mode.
pub(super) fn changes_rights(head: &str, parts: &[Part]) -> bool {
    let mode = |part: &Part| match decode_literal_word(&part.text) {
        Some(word) if word.starts_with("--") => word.starts_with("--m"),
        Some(word) => word.starts_with('-') && word.contains('m'),
        None => true,
    };
    match head {
        "chmod" | "chown" | "chgrp" => true,
        "mkdir" | "install" => parts.iter().skip(1).any(mode),
        _ => false,
    }
}

/// A `cd`, `pushd` or `popd` call whose folder the scan has just followed.
pub(super) struct Entry<'a> {
    pub(super) parts: &'a [Part],
    /// The folder the shell was in, as `$PWD` spells it.
    pub(super) before: Option<PathBuf>,
    pub(super) cdpath: bool,
    /// A command before this one may have changed who can enter a folder
    /// (see [`changes_rights`]).
    pub(super) rights_changed: bool,
    pub(super) project_root: &'a Path,
    pub(super) operation: AccessOperation,
}

impl Entry<'_> {
    /// Asks for the folder `cwd` that the call enters, and for both folders
    /// it may enter when the shell may be refused the shortened one. A folder
    /// the scan can't place, such as one through `/proc/self/cwd`, makes
    /// `cwd` unknown, and the line then needs the exact command.
    pub(super) fn ask(
        &self,
        cwd: &mut Option<PathBuf>,
        asks: &mut Vec<PermissionAsk>,
        seen: &mut HashSet<String>,
        unknown_cwd: &mut bool,
    ) {
        let either = self.either_folder(cwd.as_deref());
        let mut ask = |folder: &Path| {
            if let Some(path) = resolve_physical(folder) {
                let (root, operation) = (self.project_root, self.operation);
                push_external_path(asks, seen, root, &path, operation, None);
                return true;
            }
            if let Some(path) = ProcessPath::of(folder) {
                *unknown_cwd = true;
                path.push(asks, seen, self.operation, GrantKind::Subtree);
            }
            false
        };
        if !cwd.as_deref().is_some_and(&mut ask) {
            *cwd = None;
            self.report_start();
        }
        for folder in either.iter().flatten() {
            ask(folder);
        }
    }

    /// Tell the report of the scan the certain start of a folder that the scan
    /// can't follow.
    fn report_start(&self) {
        let command = |part: &&Part| decode_literal_word(&part.text).as_deref() == Some("command");
        let start = self.parts.iter().take_while(command).count();
        let call = &self.parts[start..];
        let head = call
            .first()
            .and_then(|part| decode_literal_word(&part.text));
        let Some(word) = path_args(call)
            .next()
            .filter(|_| matches!(head.as_deref(), Some("cd" | "pushd")))
        else {
            return;
        };
        if self.cdpath && searches_cdpath(&decode_literal_prefix(word)) {
            return;
        }
        let vars = KnownVars::ALL;
        known_start::entered(word, self.before.as_deref(), vars, self.operation);
    }

    /// The shortened folder and the operand as written, when bash may enter
    /// either: the shortened one refuses entry now or after a command before
    /// this one, or one of them leads through a folder of a process, which
    /// the shell may not find. A shortened folder that the scan doesn't count
    /// on for another reason, such as `make` before the `cd`, only leaves
    /// `entered` unknown.
    fn either_folder(&self, entered: Option<&Path>) -> Option<[PathBuf; 2]> {
        let joined = self.operand()?;
        let folded = super::super::normalize_path(&joined);
        if folded == joined {
            return None;
        }
        let either = match entered {
            Some(entered) if entered == folded => resolve_physical(&folded).is_none(),
            Some(_) => true,
            None => self.rights_changed || refuses_entry(&folded),
        };
        either.then_some([folded, joined])
    }

    /// The operand of a `cd` without `-P`, or of a `pushd`, as an absolute
    /// path that still has its `..`.
    fn operand(&self) -> Option<PathBuf> {
        // `command` before the builtin changes nothing here.
        let start = self
            .parts
            .iter()
            .position(|part| decode_literal_word(&part.text).as_deref() != Some("command"))?;
        let pushd = match decode_literal_word(&self.parts[start].text)?.as_str() {
            "cd" => false,
            "pushd" => true,
            _ => return None,
        };
        let words = cd_words(&self.parts[start..])?;
        if !pushd && cd_physical(&words) {
            return None;
        }
        let cwd = self.before.as_deref();
        let text = match cd_operands(&words) {
            [CdWord::Literal(word), ..] => word.clone(),
            [CdWord::Expanded(raw), ..] => expanded_text(raw, cwd).ok()?,
            [] => return None,
        };
        let names_no_folder = text == "-" || (pushd && !pushd_directory_word(&text, true));
        if names_no_folder || (self.cdpath && searches_cdpath(&text)) {
            return None;
        }
        cd_joined(&text, cwd)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::scan_with_project_root;
    use crate::bash_permissions::{PermissionAsk, PermissionKind};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// A project with the folder `share`, `out -> /usr/lib` and, through a
    /// process folder, `deep -> /proc/self/root/usr/lib`.
    fn project() -> (tempfile::TempDir, PathBuf) {
        let (temp, project) = crate::bash_permissions::scanner_review_one_tests::project();
        std::fs::create_dir(project.join("share")).unwrap();
        symlink("/usr/lib", project.join("out")).unwrap();
        symlink("/proc/self/root/usr/lib", project.join("deep")).unwrap();
        (temp, project)
    }

    fn lock(folder: &Path, mode: u32) {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn folders(asks: &[PermissionAsk]) -> Vec<&Path> {
        asks.iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .flat_map(|ask| &ask.targets)
            .map(|target| target.path.as_path())
            .collect()
    }

    fn exact(asks: &[PermissionAsk]) -> bool {
        asks.iter().any(|ask| ask.reason.is_some())
    }

    /// Bash can't enter `share`, so it follows the link and reads
    /// `/usr/share/z`.
    #[test]
    fn a_folder_nobody_can_enter_does_not_hide_the_one_behind_the_link() {
        let (_temp, project) = project();
        let share = project.join("share");
        let scan = |line: &str| scan_with_project_root(line, &project, &project);
        let lines = [
            ("cd out/../share && cat z", "/usr/share"),
            ("pushd out/../share && cat z", "/usr/share"),
            ("command cd out/../share && cat z", "/usr/share"),
            ("cd deep/../share && cat z", "/proc/self"),
        ];
        for (line, _) in &lines[..2] {
            let asks = scan(line);
            assert!(
                folders(&asks).is_empty() && !exact(&asks),
                "{line}: {asks:?}"
            );
        }
        lock(&share, 0);
        // Root can enter every folder, and so can its shell.
        let refused = std::fs::symlink_metadata(share.join("none"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
        let asks: Vec<_> = lines.iter().map(|(line, _)| scan(line)).collect();
        lock(&share, 0o755);
        if !refused {
            return;
        }
        for ((line, folder), asks) in lines.iter().zip(&asks) {
            assert!(
                folders(asks).contains(&Path::new(folder)),
                "{line}: {asks:?}"
            );
            assert!(exact(asks), "{line}: {asks:?}");
        }
    }

    /// The line changes the folder before `cd` runs, so it may refuse then.
    #[test]
    fn a_folder_the_line_may_lock_first_counts_with_the_one_behind_the_link() {
        let (_temp, project) = project();
        for line in [
            "chmod 0 share; cd out/../share && cat z",
            "mkdir -m 0 locked; cd out/../locked && cat z",
            "chmod 0 share; cd deep/../share && cat z",
        ] {
            let asks = scan_with_project_root(line, &project, &project);
            let folder = match line {
                line if line.contains("deep") => "/proc/self",
                line if line.contains("mkdir") => "/usr/locked",
                _ => "/usr/share",
            };
            assert!(
                folders(&asks).contains(&Path::new(folder)),
                "{line}: {asks:?}"
            );
            assert!(exact(&asks), "{line}: {asks:?}");
        }
    }

    /// Nothing in these lines refuses entry, so they get no ask for the parent
    /// of the folder behind the link.
    #[test]
    fn leaving_a_linked_folder_asks_for_no_other_folder() {
        let (_temp, project) = project();
        for line in [
            "cd out && make && cd ..",
            "bash -c 'cd out && cd ..'",
            "mkdir new; cd out/../new && cat z",
        ] {
            let asks = scan_with_project_root(line, &project, &project);
            let other = |folder: &&Path| !folder.starts_with("/usr/lib");
            assert!(!folders(&asks).iter().any(other), "{line}: {asks:?}");
        }
    }

    /// Bash enters `/etc` here, as no process folder holds an `etc`.
    #[test]
    fn a_shortened_process_folder_counts_with_the_path_as_written() {
        let (_temp, project) = project();
        let line = "cd /proc/self/root/../etc && cat passwd";
        let asks = scan_with_project_root(line, &project, &project);
        for folder in ["/proc/self/etc", "/proc/self"] {
            assert!(folders(&asks).contains(&Path::new(folder)), "{asks:?}");
        }
        assert!(exact(&asks), "{asks:?}");
    }
}
