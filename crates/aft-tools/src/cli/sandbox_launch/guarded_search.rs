//! Replaces a PATH shim with the actual searching program, without starting AFT.

use aft::bash_permissions::scan::guarded_search::{recursive, PROGRAMS};
use aft_base::guarded_search::{notice, omitted, Folder};
use cortexkit_sandbox as native;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub fn run(args: &[OsString]) -> ExitCode {
    let [shim, home, program, args @ ..] = args else {
        return ExitCode::from(2);
    };
    let Some(program) = program.to_str().filter(|name| PROGRAMS.contains(name)) else {
        return ExitCode::from(2);
    };
    match exec(Path::new(shim), Path::new(home), program, args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, message)) => {
            let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), message.as_bytes());
            ExitCode::from(code)
        }
    }
}

fn exec(shim: &Path, home: &Path, program: &str, args: &[OsString]) -> Result<(), (u8, String)> {
    let setup_error = |error| (126, format!("AFT: cannot prepare {program}: {error}\n"));
    let old = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let path = std::env::join_paths(std::env::split_paths(&old).filter(|entry| entry != shim))
        .map_err(|error| setup_error(error.to_string()))?;
    let cwd = std::env::current_dir().map_err(|error| setup_error(error.to_string()))?;
    let executable = which::which_in(program, Some(&path), &cwd)
        .map_err(|_| (127, format!("{program}: command not found\n")))?;

    let folders = if recursive(program, args.iter().map(|arg| arg.as_bytes())) {
        let mut starts = vec![cwd.clone()];
        starts.extend(args.iter().filter_map(|arg| existing_folder(&cwd, arg)));
        omitted(home, &starts)
    } else {
        Vec::new()
    };
    let Some(message) = notice(&folders) else {
        let error = Command::new(&executable)
            .arg0(program)
            .args(args)
            .env("PATH", path)
            .exec();
        return Err(setup_error(error.to_string()));
    };

    let profile = read_deny_profile(&cwd, folders).map_err(setup_error)?;
    let fd = super::native::stage_profile(&profile, &native::SandboxOptionalRules::default())
        .map_err(|error| setup_error(error.to_string()))?;
    let mut launch = vec![OsString::from("--profile-fd"), fd.to_string().into()];
    launch.extend([OsString::from("--"), executable.into_os_string()]);
    launch.extend_from_slice(args);
    // This entry point runs before AFT starts any threads. The launcher
    // inherits the cleaned PATH and execs the target with its original argv.
    std::env::set_var("PATH", path);
    let _ = std::io::Write::write_fmt(&mut std::io::stderr().lock(), format_args!("{message}\n"));
    // SAFETY: this early CLI entry owns its descriptors, and only the profile
    // descriptor is handed to the native launcher. Stdin/stdout/stderr stay open.
    unsafe { native::run_launcher(launch, &[], false) }
        .map_err(|error| setup_error(error.to_string()))
}

fn existing_folder(cwd: &Path, argument: &OsStr) -> Option<PathBuf> {
    if argument.is_empty() || argument.as_bytes().starts_with(b"-") {
        return None;
    }
    let path = cwd.join(argument);
    path.is_dir()
        .then(|| aft_base::path_resolution::resolve(&path, false))
        .flatten()
}

fn read_deny_profile(cwd: &Path, folders: Vec<Folder>) -> Result<native::SandboxProfile, String> {
    let mut profile = native::SandboxProfile::build(
        vec![PathBuf::from("/")],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        folders.into_iter().map(|folder| folder.path).collect(),
        Vec::new(),
        Vec::new(),
        cwd.to_path_buf(),
    )
    .map_err(|error| error.to_string())?;
    profile.reads = native::ReadPolicy::DenyList;
    profile.deny_writes_to_read_denied = false;
    Ok(profile)
}
