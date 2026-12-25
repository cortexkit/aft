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
