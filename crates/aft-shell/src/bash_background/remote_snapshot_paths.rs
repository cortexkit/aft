use super::*;
use crate::process_spawn::CommandExt as _;

/// The checkout as the working folder of a Git process. Git for Windows can't
/// work in a folder named with the `\\?\` prefix.
fn git_folder(checkout: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    return std::borrow::Cow::Owned(crate::windows_path::normalize_windows_path(checkout));
    #[cfg(not(windows))]
    std::borrow::Cow::Borrowed(checkout)
}

pub(super) fn staged_changes(checkout: &Path, git: &Path, deadline: Instant) -> bool {
    if Instant::now() >= deadline || !checkout.join(".git").exists() {
        return false;
    }
    let mut builder = crate::effective_path::new_command(git);
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            builder.env_remove(name);
        }
    }
    let mut command = builder.env("GIT_OPTIONAL_LOCKS", "0").build();
    command
        .current_dir(git_folder(checkout))
        .args(["diff", "--cached", "--quiet"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::format::isolate_in_process_group(&mut command);
    let Ok(child) = command.spawn_locked() else {
        return false;
    };
    crate::format::wait_with_deadline(child, "git", deadline, || false)
        .is_ok_and(|output| output.status.code() == Some(1) && output.stderr.is_empty())
}

/// Match the runner's tracked/non-ignored snapshot, including new output paths.
/// Git's normal check-ignore behavior preserves tracked files even if ignored.
pub(super) fn runon_snapshot_write_target(checkout: &Path, path: &Path, deadline: Instant) -> bool {
    let Ok(relative) = path.strip_prefix(checkout) else {
        return false;
    };
    if relative.starts_with("target") || Instant::now() >= deadline {
        return false;
    }
    if path.is_dir() && runon_snapshot_directory_known(checkout, path, Path::new("git"), deadline) {
        return true;
    }
    let mut builder = crate::effective_path::new_command("git");
    let mut command = builder.env("GIT_OPTIONAL_LOCKS", "0").build();
    command
        .current_dir(git_folder(checkout))
        .args(["check-ignore", "-q", "--"])
        .arg(relative)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::format::isolate_in_process_group(&mut command);
    let Ok(child) = command.spawn_locked() else {
        return false;
    };
    crate::format::wait_with_deadline(child, "git", deadline, || false)
        .is_ok_and(|output| output.status.code() == Some(1))
}

/// The new file at `path`: one that doesn't exist here and that Git doesn't
/// track, also not in other letter case or as a folder. `None` when it isn't
/// new or that isn't certain, for example because Git gave no answer.
pub(super) fn new_server_file(
    checkout: &Path,
    cwd: &Path,
    path: &Path,
    deadline: Instant,
) -> Option<crate::bash_background::persistence::NewServerFile> {
    let missing = std::fs::symlink_metadata(path)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    if !missing || Instant::now() >= deadline {
        return None;
    }
    // Windows calls a path below a file missing, too.
    let below_a_file = path
        .ancestors()
        .skip(1)
        .find_map(|parent| std::fs::metadata(parent).ok())
        .is_some_and(|parent| !parent.is_dir());
    if below_a_file {
        return None;
    }
    let checkout_path = slashed(path.strip_prefix(checkout).ok()?)?;
    // The shell can expand these to other names.
    if checkout_path.contains(['*', '?', '[', '{']) {
        return None;
    }
    let mut builder = crate::effective_path::new_command("git");
    let mut command = builder.env("GIT_OPTIONAL_LOCKS", "0").build();
    // A setting for all pathspecs would change what the one below means.
    for name in ["LITERAL", "GLOB", "NOGLOB", "ICASE"] {
        command.env_remove(format!("GIT_{name}_PATHSPECS"));
    }
    command
        .current_dir(git_folder(checkout))
        .args(["ls-files", "--cached", "-z", "--"])
        .arg(format!(":(literal,icase){checkout_path}"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::format::isolate_in_process_group(&mut command);
    let child = command.spawn_locked().ok()?;
    let output = crate::format::wait_with_deadline(child, "git", deadline, || false).ok()?;
    (output.status.success() && output.stdout.is_empty()).then(|| {
        crate::bash_background::persistence::NewServerFile {
            path: relative_to(cwd, path).unwrap_or_else(|| checkout_path.clone()),
            checkout_path,
        }
    })
}

/// `path` with `/` between its parts, when each part is a plain name.
fn slashed(path: &Path) -> Option<String> {
    let parts: Option<Vec<_>> = path
        .components()
        .map(|part| match part {
            std::path::Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    parts.map(|parts| parts.join("/"))
}

/// `path` as a command in `cwd` names it, with `..` for each folder above.
fn relative_to(cwd: &Path, path: &Path) -> Option<String> {
    let (up, base) = cwd
        .ancestors()
        .enumerate()
        .find(|(_, base)| path.starts_with(base))?;
    Some("../".repeat(up) + &slashed(path.strip_prefix(base).ok()?)?)
}

pub(super) fn runon_snapshot_directory_known(
    checkout: &Path,
    path: &Path,
    git: &Path,
    deadline: Instant,
) -> bool {
    let Ok(relative) = path.strip_prefix(checkout) else {
        return false;
    };
    // The MOTOR build runner's snapshot contract (MOTOR repository,
    // docs/snapshot-contents.md, sections 2–3) carries existing tracked files and
    // non-ignored untracked files, but reserves each checkout's top-level target
    // for runner-owned build output. Ask Git itself about standard excludes and
    // tracked overrides; a directory needs a copied file beneath it as proof.
    // Uncertain membership retains the failure cwd and its checkout-escape
    // refusals, rather than assuming a directory change succeeds remotely.
    if Instant::now() >= deadline || relative.starts_with("target") || !path.is_dir() {
        return false;
    }
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    let mut builder = crate::effective_path::new_command(git);
    let mut command = builder.env("GIT_OPTIONAL_LOCKS", "0").build();
    command
        .current_dir(git_folder(checkout))
        .arg("--literal-pathspecs")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ])
        .arg(relative)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Source-file lists regularly exceed capture_probe_command's 4 KiB limit.
    // Use the normal bounded capture; truncated output still stays unknown.
    crate::format::isolate_in_process_group(&mut command);
    let Ok(child) = command.spawn_locked() else {
        return false;
    };
    let Ok(files) = crate::format::wait_with_deadline(child, "git", deadline, || false) else {
        return false;
    };
    // Capture decodes bytes lossily; a replacement path is not evidence that
    // the listed file still exists in the working tree.
    files.status.success()
        && !files.truncated
        && !files.stdout.contains('\u{fffd}')
        && files.stdout.split_terminator('\0').any(|file| {
            !Path::new(file).starts_with("target")
                && std::fs::symlink_metadata(checkout.join(file))
                    .is_ok_and(|metadata| !metadata.is_dir())
        })
}

/// How long the write check of one remote command may ask Git which files the
/// build server copies. A file that Git doesn't tell about in time isn't refused
/// here; the server keeps its copy of the tracked files read-only anyway.
#[cfg(not(any(test, feature = "test-support")))]
const SNAPSHOT_LOOK_LIMIT: Duration = Duration::from_secs(2);
// Tests check the refusal itself, also where starting Git takes seconds.
#[cfg(any(test, feature = "test-support"))]
const SNAPSHOT_LOOK_LIMIT: Duration = Duration::from_secs(30);

#[cfg(test)]
pub(super) fn runon_write_refusal(command: &str, request: &RunRequest) -> Option<String> {
    runon_new_files(command, request).err()
}

/// The new files that `command` writes into the checkout, or the refusal of a
/// command that writes files the project has already: their changes would stay
/// on the build server.
pub(super) fn runon_new_files(
    command: &str,
    request: &RunRequest,
) -> Result<Vec<NewServerFile>, String> {
    let deadline = Instant::now() + SNAPSHOT_LOOK_LIMIT;
    let checkout = compared_path(canonicalized_path(Path::new(&request.workspace_key)));
    let checkout = checkout.as_path();
    let cwd = compared_path(PathBuf::from(&request.cwd));
    let cwd = cwd.as_path();
    let returned: Vec<_> = request
        .return_paths
        .iter()
        .map(|path| crate::system_temp::resolve_as_bash(&cwd.join(path)))
        .collect();
    let paths = crate::bash_permissions::writes::runon_targets(command, cwd, checkout, &|path| {
        runon_snapshot_directory_known(checkout, path, Path::new("git"), deadline)
    });
    let mut new_files = Vec::new();
    let paths: Vec<_> = paths
        .into_iter()
        .filter(|target| {
            if returned.contains(&target.path) {
                return false;
            }
            // Other directory outputs remain protected by the server's read-only checkout.
            if target.allows_returned_descendants
                && returned
                    .iter()
                    .any(|path| path != &target.path && path.starts_with(&target.path))
            {
                return false;
            }
            if !runon_snapshot_write_target(checkout, &target.path, deadline) {
                return false;
            }
            // A requested file below this path means that it is a folder.
            let folder = returned.iter().any(|path| path.starts_with(&target.path));
            let new = (target.creates && !folder)
                .then(|| new_server_file(checkout, cwd, &target.path, deadline))
                .flatten();
            let refused = new.is_none();
            new_files.extend(new);
            refused
        })
        .map(|target| target.path)
        .collect();
    let Some(first) = paths.first() else {
        return Ok(new_files);
    };
    let mut display = display_path_text(first).into_owned();
    if paths.len() > 1 {
        display.push_str(&format!(" (and {} more)", paths.len() - 1));
    }
    Err(RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &display))
}
