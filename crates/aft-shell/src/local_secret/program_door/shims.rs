use super::{
    client, search_path, shim_policy, shim_script, ClientLaunch, EligibleDoor, Environment,
};
use crate::local_secret::sudo_shape::SUDO_PATH;
use aft_base::config::SandboxProgramPolicy::{self, Ask, Inside};
use aft_base::pinned_executable::{task_executable, TASK_IMAGE_DIR};
use aft_db::asked_programs::{self, CallRule, Only};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(target_os = "linux")]
use std::os::unix::fs::symlink;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const SHIMS: &str = "shims";
const CLIENTS: &str = "door-clients";
const MANIFEST: &str = "program-door.json";
#[cfg(target_os = "macos")]
const CLIENT_ARG: &str = "__program-door";
pub(super) const GH_MANIFEST_ENV: &str = "AFT_PROGRAM_DOOR_GH_MANIFEST";

#[derive(Serialize, Deserialize)]
struct Target {
    executable: Vec<u8>,
    no_login: bool,
    suppressed: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    endpoint: Vec<u8>,
    #[serde(default)]
    open: bool,
    targets: BTreeMap<String, Target>,
    // The client needs to compare values, not recover them from disk. In
    // particular, values that contain credentials must not go into a request.
    initial: Vec<(Vec<u8>, [u8; 32])>,
    command_names: Vec<Vec<u8>>,
}

pub(super) fn discover(
    door: &EligibleDoor,
    session: &str,
    policies: &BTreeMap<String, SandboxProgramPolicy>,
    cwd: &Path,
    environment: &Environment,
) -> BTreeMap<String, PathBuf> {
    let enabled = |name| {
        name != "gh" && name != "sudo" && door.serves(name) && policies.get(name) != Some(&Inside)
    };
    let names = asked_programs::PROGRAMS
        .iter()
        .flat_map(|program| {
            std::iter::once(&program.primary)
                .chain(program.alias.as_ref())
                .filter(|invocation| enabled(invocation.name))
                .filter(move |invocation| match invocation.calls {
                    CallRule::Only(Only::Subcommands(words)) => shim_policy::remaining_words(
                        words,
                        shim_policy::suppressed_word(
                            asked_programs::ProgramEntry {
                                program,
                                invocation,
                            },
                            policies,
                        ),
                    )
                    .next()
                    .is_some(),
                    _ => true,
                })
                .map(|invocation| invocation.name)
        })
        .chain(policies.iter().filter_map(|(name, policy)| {
            (*policy == Ask && enabled(name.as_str())).then_some(name.as_str())
        }))
        .collect::<BTreeSet<_>>();
    let path = environment
        .get(OsStr::new("PATH"))
        .map(OsString::as_os_str)
        .unwrap_or_else(|| OsStr::new("/usr/bin:/bin"));
    let mut found: BTreeMap<_, _> = search_path::programs_on_path(path, cwd, names)
        .into_iter()
        .collect();
    let own = std::env::current_exe()
        .ok()
        .and_then(|path| path.metadata().ok());
    found.retain(|_, path| {
        !own.as_ref().is_some_and(|own| {
            path.metadata()
                .is_ok_and(|target| target.ino() == own.ino() && target.dev() == own.dev())
        })
    });
    if let Some(executable) = trusted_sudo(session) {
        found.insert("sudo".into(), executable);
    }
    if door.serves("gh") && policies.get("gh") != Some(&Inside) {
        if let Some(real) = environment
            .get(OsStr::new(crate::gh_shim_paths::GH_SHIMS_DIR_ENV))
            .and_then(|managed| {
                aft_github::gh_shim::native_guard::door_target(Path::new(managed), path, cwd)
            })
        {
            found.insert("gh".into(), real);
        }
    }
    found
}

pub(super) fn trusted_sudo(session: &str) -> Option<PathBuf> {
    crate::local_secret::sudo_approval::verify_binary(session).ok()?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(executable) = crate::local_secret::sudo_approval::test_support::executable(session)
    {
        return Some(executable);
    }
    Some(SUDO_PATH.into())
}

pub(super) fn install(
    task_io: &Path,
    fallback_image: &Path,
    endpoint: &Path,
    programs: &BTreeMap<String, PathBuf>,
    policies: &BTreeMap<String, SandboxProgramPolicy>,
    cwd: &Path,
    environment: &Environment,
    command_names: &BTreeSet<OsString>,
    open: bool,
) -> io::Result<Vec<PathBuf>> {
    let image = task_executable(task_io);
    let root = image.parent().expect("task image has a parent");
    let shims = root.join(SHIMS);
    #[cfg(target_os = "linux")]
    let clients = root.join(CLIENTS);
    let metadata = root.join(MANIFEST);
    #[cfg(target_os = "macos")]
    let client_image = if image.is_file() {
        &image
    } else {
        fallback_image
    }
    .canonicalize()?;
    #[cfg(target_os = "linux")]
    let mut files = vec![image.clone()];
    #[cfg(target_os = "macos")]
    let mut files = vec![client_image.clone()];
    aft_base::private_storage::create_dir_all(&shims)?;
    #[cfg(target_os = "linux")]
    if !image.is_file() {
        // A test or an unpinned process has no process-level image. Give this
        // task its own file so replacement of the original cannot change it.
        aft_base::pinned_executable::link_or_copy(fallback_image, &image)?;
    }
    if let Some(gh_dir) = environment.get(OsStr::new(crate::gh_shim_paths::GH_SHIMS_DIR_ENV)) {
        let gh_dir = Path::new(gh_dir);
        #[cfg(target_os = "macos")]
        install_macos_gh(&gh_dir.join("gh"), &shims.join("gh"), &metadata, &mut files)?;
        #[cfg(target_os = "linux")]
        if gh_dir != shims {
            // Unpinned launches may have prepared gh in a shared directory.
            // Reuse that managed entry beside the asking shims.
            let gh = gh_dir.join("gh");
            let retained = shims.join("gh");
            match fs::symlink_metadata(&gh) {
                Ok(meta) if meta.is_symlink() => {
                    symlink(gh_dir.join(fs::read_link(gh)?), retained)?
                }
                Ok(meta) if meta.is_file() => {
                    fs::copy(gh, &retained)?;
                    files.push(retained);
                }
                Ok(_) => return Err(io::Error::other("unexpected gh shim file type")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    let home = environment
        .get(OsStr::new("HOME"))
        .map_or(Path::new("/"), Path::new);
    let mut targets = BTreeMap::new();
    for (name, real) in programs {
        let entry = asked_programs::lookup(name);
        let suppressed = entry.and_then(|entry| shim_policy::suppressed_word(entry, policies));
        let no_login = entry.is_some_and(|entry| {
            entry.skip_without_login(&[] as &[&str], cfg!(target_os = "macos"), |place| {
                place.locations().any(|location| {
                    location
                        .paths(home, cwd, |key| environment.get(OsStr::new(key)).cloned())
                        .iter()
                        .any(|path| match fs::metadata(path) {
                            Ok(_) => true,
                            Err(error) => error.kind() != io::ErrorKind::NotFound,
                        })
                })
            })
        });
        let shim = shims.join(name);
        // The managed gh entry already owns its name and routes calls before
        // using the metadata below. Only construct a client shim for other names.
        if name != "gh" {
            #[cfg(target_os = "linux")]
            if let Some(entry) = entry.filter(|entry| entry.invocation.fast_path) {
                if !clients.is_dir() {
                    aft_base::private_storage::create_dir(&clients)?;
                }
                let client = clients.join(name);
                symlink("../aft", &client)?;
                let exec = shim_script::exec(&client, &[]);
                write_script(&shim, &shim_script::script(entry, suppressed, real, &exec))?;
                files.push(shim);
            } else {
                symlink("../aft", &shim)?;
            }
            #[cfg(target_os = "macos")]
            {
                // The Seatbelt profile resolves links to their targets before
                // it grants reads. Use an ordinary script with an exact grant.
                let exec = shim_script::exec(
                    &client_image,
                    &[
                        OsStr::new(CLIENT_ARG),
                        OsStr::new(name),
                        metadata.as_os_str(),
                    ],
                );
                let script = if let Some(entry) = entry.filter(|entry| entry.invocation.fast_path) {
                    shim_script::script(entry, suppressed, real, &exec)
                } else {
                    [b"#!/bin/sh\n".as_slice(), &exec].concat()
                };
                write_script(&shim, &script)?;
                files.push(shim);
            }
        }
        targets.insert(
            name.clone(),
            Target {
                executable: real.as_os_str().as_bytes().to_vec(),
                no_login,
                suppressed: suppressed.map(str::to_owned),
            },
        );
    }
    let manifest = Manifest {
        endpoint: endpoint.as_os_str().as_bytes().to_vec(),
        open,
        targets,
        initial: environment
            .iter()
            .map(|(key, value)| {
                (
                    key.as_bytes().to_vec(),
                    *blake3::hash(value.as_bytes()).as_bytes(),
                )
            })
            .collect(),
        command_names: command_names
            .iter()
            .map(|name| name.as_bytes().to_vec())
            .collect(),
    };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&metadata)?;
    let mut writer = io::BufWriter::new(file);
    serde_json::to_writer(&mut writer, &manifest)?;
    writer.flush()?;
    files.push(metadata);
    Ok(files)
}

fn write_script(path: &Path, script: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)?
        .write_all(script)
}

#[cfg(target_os = "macos")]
fn install_macos_gh(
    source: &Path,
    retained: &Path,
    manifest: &Path,
    files: &mut Vec<PathBuf>,
) -> io::Result<()> {
    match fs::symlink_metadata(source) {
        Ok(meta) if meta.is_symlink() => {
            let executable = source.canonicalize()?;
            if source == retained {
                fs::remove_file(source)?;
            }
            let mut script = format!("#!/bin/sh\nexport {GH_MANIFEST_ENV}=").into_bytes();
            shim_script::quote(&mut script, manifest.as_os_str());
            // Tell the managed shim where this script lives so it does not
            // mistake the script for the person's gh and invoke itself again.
            script
                .extend(format!("\nexport {}=", crate::gh_shim_paths::GH_SHIMS_DIR_ENV).as_bytes());
            shim_script::quote(
                &mut script,
                retained
                    .parent()
                    .expect("retained gh has a parent")
                    .as_os_str(),
            );
            script.push(b'\n');
            script.extend(shim_script::exec(&executable, &[OsStr::new("gh-shim")]));
            write_script(retained, &script)?;
            files.extend([executable, retained.to_path_buf()]);
        }
        Ok(meta) if meta.is_file() => {
            if source != retained {
                fs::copy(source, retained)?;
            }
            files.push(retained.to_path_buf());
        }
        Ok(_) => return Err(io::Error::other("unexpected gh shim file type")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

pub(super) fn prepend_to_path(
    task_io: &Path,
    environment: &mut Environment,
) -> io::Result<OsString> {
    let shims = task_io.join(TASK_IMAGE_DIR).join(SHIMS);
    let old = environment
        .get(OsStr::new("PATH"))
        .map(OsString::as_os_str)
        .unwrap_or_else(|| OsStr::new("/usr/bin:/bin"));
    let path = std::env::join_paths(
        std::iter::once(shims.clone())
            .chain(std::env::split_paths(old).filter(|entry| entry != &shims)),
    )
    .map_err(io::Error::other)?;
    environment.insert("PATH".into(), path.clone());
    Ok(path)
}

fn shim_root(path: &Path) -> Option<&Path> {
    let directory = path.parent()?;
    let root = directory.parent()?;
    (matches!(directory.file_name()?.to_str()?, SHIMS | CLIENTS)
        && root.file_name()? == TASK_IMAGE_DIR)
        .then_some(root)
}

pub(super) fn is_task_shims(directory: &Path) -> bool {
    shim_root(&directory.join("gh")).is_some()
}

/// Dispatch before CLI parsing, including arguments that look like AFT flags.
/// The daemon trusts its launch inventory, not the target in the shim manifest.
pub fn dispatch_shim(mut argv: impl Iterator<Item = OsString>) -> Option<i32> {
    let argv0 = PathBuf::from(argv.next()?);
    #[cfg(target_os = "macos")]
    let mut argv = argv.peekable();
    #[cfg(target_os = "macos")]
    if argv.peek().is_some_and(|arg| arg == CLIENT_ARG) {
        argv.next();
        return Some(dispatch_explicit(argv).unwrap_or(client::REFUSED));
    }
    let name = argv0.file_name()?.to_str()?;
    if name == "gh" {
        return None;
    }
    dispatch(
        &argv0,
        name,
        || argv.collect(),
        |launch, args| Some(client::exec_inside(launch, args)),
    )
}

#[cfg(target_os = "macos")]
fn dispatch_explicit(mut args: impl Iterator<Item = OsString>) -> Option<i32> {
    let name = args.next()?;
    let name = name.to_str()?;
    let manifest = PathBuf::from(args.next()?);
    if name == "gh" || !manifest.is_absolute() {
        return None;
    }
    dispatch_manifest(
        &manifest,
        name,
        true,
        || args.collect(),
        |launch, args| Some(client::exec_inside(launch, args)),
    )
}

/// Called only at the managed shim's ordinary native launch boundary. `None`
/// keeps its original native path, including when the door answers RunInside.
pub fn dispatch_managed_gh(args: &[OsString]) -> Option<i32> {
    let mut invocation = std::env::args_os();
    let argv0 = PathBuf::from(invocation.next()?);
    #[cfg(target_os = "macos")]
    if invocation.next().is_some_and(|word| word == "gh-shim") {
        // The managed shim has already chosen the person's-login route. Its
        // manifest only locates the door; the listener checks session and argv.
        let manifest = PathBuf::from(std::env::var_os(GH_MANIFEST_ENV)?);
        if manifest.is_absolute() {
            return dispatch_manifest(&manifest, "gh", true, || args.to_vec(), |_, _| None);
        }
        return None;
    }
    if argv0.file_name()? != "gh" {
        return None;
    }
    dispatch(&argv0, "gh", || args.to_vec(), |_, _| None)
}

fn dispatch(
    argv0: &Path,
    name: &str,
    args: impl FnOnce() -> Vec<OsString>,
    inside: impl Fn(&ClientLaunch, &[OsString]) -> Option<i32>,
) -> Option<i32> {
    let path = if argv0.components().count() > 1 {
        argv0.to_owned()
    } else {
        let path = std::env::var_os("PATH")?;
        let directories: Vec<_> = std::env::split_paths(&path).collect();
        // Avoid filesystem lookups for normal invocations of AFT, but keep
        // finding a shim when the shell prepends another directory to PATH.
        if !directories
            .iter()
            .any(|dir| shim_root(&dir.join(name)).is_some())
        {
            return None;
        }
        search_path::find(&directories, &std::env::current_dir().ok()?, name)?
    };
    let root = shim_root(&path)?;
    let from_shell = path.parent()?.file_name()? == CLIENTS;
    dispatch_manifest(&root.join(MANIFEST), name, from_shell, args, inside)
}

fn dispatch_manifest(
    path: &Path,
    name: &str,
    from_shell: bool,
    args: impl FnOnce() -> Vec<OsString>,
    inside: impl Fn(&ClientLaunch, &[OsString]) -> Option<i32>,
) -> Option<i32> {
    if path.file_name()? != MANIFEST || path.parent()?.file_name()? != TASK_IMAGE_DIR {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let target = manifest.targets.get(name)?;
    let initial: BTreeMap<_, _> = manifest
        .initial
        .into_iter()
        .map(|(name, hash)| (OsString::from_vec(name), hash))
        .collect();
    let launch = ClientLaunch {
        program: name.to_owned(),
        executable: OsString::from_vec(target.executable.clone()).into(),
        endpoint: OsString::from_vec(manifest.endpoint).into(),
        initial: Environment::new(),
        command_names: manifest
            .command_names
            .into_iter()
            .map(OsString::from_vec)
            .collect(),
        inside: false,
        no_login: target.no_login,
        open: manifest.open,
    };
    client::run(
        &launch,
        args(),
        initial.keys(),
        |name, value| {
            initial
                .get(name)
                .is_some_and(|hash| hash == blake3::hash(value.as_bytes()).as_bytes())
        },
        target.suppressed.as_deref(),
        from_shell,
        inside,
    )
}

#[cfg(test)]
#[path = "shim_tests.rs"]
mod tests;
