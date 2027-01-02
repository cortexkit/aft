//! Read-only Git state for app surfaces, separate from project indexing.

use crate::git_revision::{run_bounded, GitFailure, GitOutput, Sink, SMALL_OUTPUT_BYTES};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const BUDGET: Duration = Duration::from_secs(2);
const MAX_CHANGED_FILES: usize = 10_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State {
    Repository {
        head: Head,
        usual_branch: Option<String>,
        changed_files: Option<usize>,
    },
    NoRepository,
    Unreadable(Reason),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Head {
    Branch(String),
    Commit(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    Missing,
    NotAFolder,
    NoAccess,
    NetworkFolder,
    NotOpenedYet,
    GitMissing,
    GitFailed,
}

pub struct Reading {
    pub state: State,
    pub watch: Option<Watch>,
}

impl From<State> for Reading {
    fn from(state: State) -> Self {
        Self { state, watch: None }
    }
}

#[derive(Clone)]
pub struct Watch {
    files: [Option<PathBuf>; 4],
    stamps: [Option<Stamp>; 4],
}

#[derive(Clone, Eq, PartialEq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Watch {
    fn new(git_dir: &Path) -> Self {
        let files = [
            Some(git_dir.join("HEAD")),
            Some(git_dir.join("index")),
            None,
            None,
        ];
        let stamps = files.each_ref().map(stamp);
        Self { files, stamps }
    }

    fn set_ref_paths(&mut self, shared: PathBuf, worktree: Option<PathBuf>) {
        for (index, path) in [(2, Some(shared)), (3, worktree)] {
            self.stamps[index] = stamp(&path);
            self.files[index] = path;
        }
    }

    pub fn changed(&self) -> bool {
        self.files.each_ref().map(stamp) != self.stamps
    }
}

fn stamp(path: &Option<PathBuf>) -> Option<Stamp> {
    let metadata = fs::metadata(path.as_ref()?).ok()?;
    Some(Stamp {
        modified: metadata.modified().ok()?,
        len: metadata.len(),
        #[cfg(unix)]
        identity: {
            use std::os::unix::fs::MetadataExt;
            (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        },
    })
}

/// The caller checks whether opening a protected folder is allowed before reading.
pub fn read(folder: &Path) -> Reading {
    if crate::network_share::network_share_of(folder).is_some() {
        return State::Unreadable(Reason::NetworkFolder).into();
    }
    match fs::metadata(folder) {
        Ok(metadata) if !metadata.is_dir() => return State::Unreadable(Reason::NotAFolder).into(),
        Ok(_) => {}
        Err(error) => {
            return State::Unreadable(match error.kind() {
                io::ErrorKind::NotFound => Reason::Missing,
                io::ErrorKind::NotADirectory => Reason::NotAFolder,
                _ => Reason::NoAccess,
            })
            .into();
        }
    }
    if fs::read_dir(folder).is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied) {
        return State::Unreadable(Reason::NoAccess).into();
    }

    let discovery = Git {
        folder,
        deadline: Instant::now() + BUDGET,
    };
    let git_dir = match discovery.small(&["rev-parse", "--absolute-git-dir"]) {
        Ok(output) if output.status.success() => line_path(&output.stdout),
        Ok(output) if output.stderr.starts_with(b"fatal: not a git repository (") => {
            return State::NoRepository.into();
        }
        Err(GitFailure::Spawn(error)) if error.kind() == io::ErrorKind::NotFound => {
            return State::Unreadable(Reason::GitMissing).into();
        }
        _ => None,
    };
    let Some((head, watch)) = git_dir.and_then(|path| discovery.head(&path)) else {
        return State::Unreadable(Reason::GitFailed).into();
    };
    let usual_branch = discovery.usual_branch(&head);
    let status = Git {
        folder,
        deadline: Instant::now() + BUDGET,
    };
    let changed_files = status.changed_files();
    Reading {
        state: State::Repository {
            head,
            usual_branch,
            changed_files,
        },
        watch: Some(watch),
    }
}

struct Git<'a> {
    folder: &'a Path,
    deadline: Instant,
}

impl Git<'_> {
    fn run(&self, args: &[&str], sink: Sink) -> Result<GitOutput, GitFailure> {
        let mut command = crate::git_probe::isolated_command();
        command
            .arg("-C")
            .arg(self.folder)
            .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath="])
            .args(args)
            // In a partial clone, a missing object would be fetched over the network.
            .env("GIT_NO_LAZY_FETCH", "1");
        run_bounded(&mut command, self.deadline, sink)
    }

    fn small(&self, args: &[&str]) -> Result<GitOutput, GitFailure> {
        self.run(args, Sink::memory(SMALL_OUTPUT_BYTES))
    }

    fn value(&self, args: &[&str]) -> Option<Vec<u8>> {
        let result = self.small(args).ok()?;
        result.status.success().then_some(result.stdout)
    }

    fn head(&self, git_dir: &Path) -> Option<(Head, Watch)> {
        let common = self.value(&["rev-parse", "--git-common-dir"])?;
        let common = self.folder.join(line_path(&common)?);
        // Older versions echo unknown rev-parse options. Those versions can
        // only open files-format repositories, so only recognize reftable here.
        let reftable = self
            .value(&["rev-parse", "--show-ref-format"])
            .is_some_and(|format| line(&format) == Some(b"reftable"));
        // Sample before resolving HEAD: a concurrent switch must not leave the
        // watch holding an older branch with the new branch's file stamps.
        let mut watch = Watch::new(git_dir);
        if reftable {
            watch.set_ref_paths(
                common.join("reftable/tables.list"),
                (common != git_dir).then(|| git_dir.join("reftable/tables.list")),
            );
        }
        let symbolic = self.small(&["symbolic-ref", "--quiet", "HEAD"]).ok()?;
        let (head, loose_ref) = if symbolic.status.success() {
            let path = line_path(&symbolic.stdout)?;
            let branch = path.strip_prefix("refs/heads").ok()?;
            if branch.as_os_str().is_empty()
                || !branch
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return None;
            }
            (
                Head::Branch(
                    branch
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                ),
                Some(path),
            )
        } else if symbolic.status.code() == Some(1) {
            let commit = self.value(&["rev-parse", "--verify", "HEAD^{commit}"])?;
            let commit = line(&commit)?;
            if !matches!(commit.len(), 40 | 64) || !commit.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            (
                Head::Commit(String::from_utf8_lossy(&commit[..12]).into_owned()),
                None,
            )
        } else {
            return None;
        };
        if let Some(reference) = loose_ref.filter(|_| !reftable) {
            let path = common.join(reference);
            let packed = (!path.exists()).then(|| common.join("packed-refs"));
            watch.set_ref_paths(path, packed);
        }
        Some((head, watch))
    }

    fn usual_branch(&self, head: &Head) -> Option<String> {
        let remotes = self.value(&["remote"])?;
        let remotes = std::str::from_utf8(&remotes)
            .ok()?
            .lines()
            .collect::<Vec<_>>();
        let tracking = match head {
            Head::Branch(branch) if !remotes.is_empty() => self
                .value(&["config", "--get", &format!("branch.{branch}.merge")])
                .and_then(|_| self.value(&["config", "--get", &format!("branch.{branch}.remote")]))
                .and_then(|remote| Some(std::str::from_utf8(line(&remote)?).ok()?.to_owned())),
            _ => None,
        };
        let remote = tracking
            .as_deref()
            .filter(|remote| remotes.contains(remote))
            .or_else(|| remotes.contains(&"origin").then_some("origin"))
            .or_else(|| {
                if remotes.len() == 1 {
                    Some(remotes[0])
                } else {
                    None
                }
            });
        if let Some(remote) = remote {
            let prefix = format!("refs/remotes/{remote}/");
            if let Some(value) =
                self.value(&["symbolic-ref", "--quiet", "--", &format!("{prefix}HEAD")])
            {
                if let Some(branch) =
                    line(&value).and_then(|name| name.strip_prefix(prefix.as_bytes()))
                {
                    return Some(String::from_utf8_lossy(branch).into_owned());
                }
            }
        }
        ["main", "master"]
            .into_iter()
            .find(|branch| {
                self.value(&[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ])
                .is_some()
            })
            .map(str::to_owned)
    }

    fn changed_files(&self) -> Option<usize> {
        let filters = self
            .small(&[
                "config",
                "--show-scope",
                "--null",
                "--get-regexp",
                r"^filter\..*\.(clean|process)$",
            ])
            .ok()?;
        if filters.status.success() {
            let entries = filters.stdout.strip_suffix(b"\0")?;
            let mut pairs = entries.split(|&byte| byte == 0);
            while let Some(scope) = pairs.next() {
                pairs.next()?;
                match scope {
                    b"global" | b"system" => {}
                    // Skip status if a filter might come from the repository.
                    _ => return None,
                }
            }
        } else if filters.status.code() != Some(1)
            || !filters.stdout.is_empty()
            || !filters.stderr.is_empty()
        {
            return None;
        }
        let result = self
            .run(
                &[
                    "status",
                    "--porcelain=v1",
                    "--no-renames",
                    "--untracked-files=normal",
                    "--ignore-submodules=dirty",
                ],
                Sink::Lines {
                    limit: 64 * 1024 * 1024,
                    lines: MAX_CHANGED_FILES,
                },
            )
            .ok()?;
        result
            .status
            .success()
            .then(|| result.stdout.iter().filter(|&&b| b == b'\n').count())
    }
}

fn line(bytes: &[u8]) -> Option<&[u8]> {
    let bytes = bytes.strip_suffix(b"\n")?;
    #[cfg(windows)]
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    (!bytes.is_empty()).then_some(bytes)
}

fn line_path(bytes: &[u8]) -> Option<PathBuf> {
    let line = line(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(OsStr::from_bytes(line)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(OsStr::new(std::str::from_utf8(line).ok()?)))
    }
}

#[cfg(test)]
mod tests;
