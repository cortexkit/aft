use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub(super) fn locate(
    git: Option<&Path>,
    install_root: impl FnOnce() -> Option<PathBuf>,
    exec_path: impl FnOnce(&Path) -> Result<PathBuf, &'static str>,
) -> Result<Option<PathBuf>, &'static str> {
    if let Some(bash) = git.and_then(sibling_install).and_then(bash_in) {
        return Ok(Some(bash));
    }
    if let Some(bash) = install_root().as_deref().and_then(bash_in) {
        return Ok(Some(bash));
    }
    let Some(git) = git else {
        return Ok(None);
    };
    // A package manager's Git launcher can live far from the installation.
    // Git's helper directory gives us another way to find the bundled Bash.
    let helpers = exec_path(git)?;
    let install = install_from_exec_path(&helpers).ok_or("unexpected Git helper directory")?;
    bash_in(install)
        .map(Some)
        .ok_or("no usable bash.exe in the reported Git installation")
}

fn bash_in(install: &Path) -> Option<PathBuf> {
    if !install.is_absolute() {
        return None;
    }
    let bash = install.join("bin").join("bash.exe");
    let metadata = std::fs::metadata(&bash).ok()?;
    (metadata.is_file() && metadata.len() > 0).then_some(bash)
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name()
        .is_some_and(|part| part.eq_ignore_ascii_case(OsStr::new(name)))
}

fn above_runtime(dir: &Path) -> Option<&Path> {
    if [
        "mingw64",
        "ucrt64",
        "clang64",
        "clangarm64",
        "mingw32",
        "usr",
    ]
    .iter()
    .any(|layout| named(dir, layout))
    {
        dir.parent()
    } else {
        Some(dir)
    }
}

fn sibling_install(git: &Path) -> Option<&Path> {
    let bin = git.parent()?;
    let parent = bin.parent()?;
    // Git's launcher is normally in cmd, but inside Git Bash the runtime's
    // own bin directory can come first on PATH.
    if named(bin, "bin") {
        above_runtime(parent)
    } else {
        Some(parent)
    }
}

fn install_from_exec_path(helpers: &Path) -> Option<&Path> {
    let libexec = helpers.parent()?;
    if !helpers.is_absolute() || !named(helpers, "git-core") || !named(libexec, "libexec") {
        return None;
    }
    above_runtime(libexec.parent()?)
}

pub(super) fn exec_path(git: &Path) -> Result<PathBuf, &'static str> {
    let mut command = Command::new(git);
    // Git otherwise echoes this override instead of locating its installation.
    command.arg("--exec-path").env_remove("GIT_EXEC_PATH");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = crate::format::capture_bounded_command(
        command,
        "git --exec-path",
        Instant::now() + Duration::from_secs(2),
        || false,
        64 * 1024,
        true,
    )
    .map_err(|error| match error {
        crate::format::FormatError::Timeout { .. } => "git --exec-path timed out",
        _ => "git --exec-path could not run",
    })?;
    if !output.status.success() {
        return Err("git --exec-path failed");
    }
    let text = output.stdout.trim_end_matches(['\r', '\n']);
    if output.truncated
        || !output.stdout_utf8_valid
        || text.is_empty()
        || text.contains(['\0', '\r', '\n'])
    {
        return Err("git --exec-path returned an invalid path");
    }
    Ok(PathBuf::from(text))
}
