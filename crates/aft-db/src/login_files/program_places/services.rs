use super::{paths, Path, PathBuf};
use crate::asked_programs::{Location, LocationBase, ServicePlace, PROGRAMS};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::FileTypeExt;

#[derive(Default)]
pub struct ServicePaths {
    /// Seatbelt needs exact socket paths, even for sockets inside a service directory.
    pub sockets: BTreeSet<PathBuf>,
    /// Bubblewrap can also mask whole directories reserved for sockets.
    pub socket_dirs: BTreeSet<PathBuf>,
    pub keys: BTreeSet<PathBuf>,
}

/// Service places are closed independently of which programs are on PATH.
/// Rows sharing a service use one set of paths, led by its primary program.
pub fn program_service_groups(
    homes: &[&Path],
    roots: &[PathBuf],
    values: impl Fn(&str) -> BTreeSet<OsString>,
) -> Vec<(&'static str, ServicePaths)> {
    PROGRAMS
        .iter()
        .enumerate()
        .filter_map(move |(index, program)| {
            let services = program.service_places;
            (!services.is_empty()
                && !PROGRAMS[..index]
                    .iter()
                    .any(|other| other.service_places == services))
            .then(|| {
                (
                    program.primary.name,
                    service_paths(services, homes, roots, &values),
                )
            })
        })
        .collect()
}

fn service_paths(
    services: &[ServicePlace],
    homes: &[&Path],
    roots: &[PathBuf],
    values: &impl Fn(&str) -> BTreeSet<OsString>,
) -> ServicePaths {
    let mut found = ServicePaths::default();
    let locations = |location: Location| match location.base {
        LocationBase::Env(key) | LocationBase::EnvList(key) | LocationBase::UnixEndpoint(key) => {
            values(key)
                .into_iter()
                .flat_map(|value| paths(location, homes, roots, &|_| Some(value.clone())))
                .collect()
        }
        _ => paths(location, homes, roots, &|_| None),
    };
    for service in services {
        match *service {
            ServicePlace::Socket(location) => {
                found
                    .sockets
                    .extend(locations(location).into_iter().filter(|path| {
                        // A Unix endpoint variable is not permission to hide an
                        // unrelated directory or regular file named in the call.
                        !matches!(location.base, LocationBase::UnixEndpoint(_))
                            || fs::metadata(path)
                                .map_or(true, |entry| entry.file_type().is_socket())
                    }));
            }
            ServicePlace::SocketDirectory(location) => {
                found.socket_dirs.extend(locations(location));
            }
            ServicePlace::Key(location) => found.keys.extend(locations(location)),
            ServicePlace::KeyInChildren { parent, file }
            | ServicePlace::SocketInChildren { parent, file } => {
                let into = if service.is_socket() {
                    &mut found.sockets
                } else {
                    &mut found.keys
                };
                for directory in locations(parent) {
                    into.extend(
                        entries(&directory)
                            .map(|entry| entry.path())
                            .filter(|path| path.is_dir())
                            .map(|path| path.join(file)),
                    );
                }
            }
        }
    }
    for directory in &found.socket_dirs {
        collect_sockets(directory, &mut found.sockets);
    }
    found
}

fn entries(directory: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
}

/// These folders hold a handful of entries. The limit only keeps a command's
/// start short if somebody stores something else there; the sockets that the
/// services are known by are listed by name and don't depend on this walk.
const MAX_WALKED_ENTRIES: usize = 2_000;

fn collect_sockets(directory: &Path, sockets: &mut BTreeSet<PathBuf>) {
    let mut directories = vec![directory.to_path_buf()];
    let mut walked = 0;
    while let Some(dir) = directories.pop() {
        for entry in entries(&dir) {
            walked += 1;
            if walked > MAX_WALKED_ENTRIES {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    tracing::warn!(
                        "a service folder has too many entries to look for all of its sockets"
                    );
                });
                return;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            // Follow links to individual sockets but not links to arbitrary
            // directory trees. The service directory itself may be a link.
            if kind.is_dir() {
                directories.push(path);
            } else if kind.is_socket()
                || (kind.is_symlink()
                    && fs::metadata(&path).is_ok_and(|m| m.file_type().is_socket()))
            {
                sockets.insert(path);
            }
        }
    }
}
