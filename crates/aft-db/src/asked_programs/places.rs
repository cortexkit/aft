use super::environment::unix_endpoint;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocationBase {
    Home,
    Absolute,
    Env(&'static str),
    EnvList(&'static str),
    UnixEndpoint(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Location {
    pub base: LocationBase,
    pub path: &'static str,
}

impl Location {
    /// A starting point for the sandbox's path resolver. No links are followed
    /// here, and relative environment paths are relative to the command folder.
    pub fn paths(
        self,
        home: &Path,
        cwd: &Path,
        getenv: impl Fn(&str) -> Option<OsString>,
    ) -> Vec<PathBuf> {
        let append_suffix = |mut location: PathBuf| {
            // A trailing separator would make a credential file unreadable
            // to a metadata lookup even though the file exists.
            if !self.path.is_empty() {
                location.push(self.path);
            }
            location
        };
        match self.base {
            LocationBase::Home => vec![home.join(self.path)],
            LocationBase::Absolute => vec![PathBuf::from(self.path)],
            LocationBase::Env(key) => getenv(key)
                .filter(|path| !path.is_empty())
                .map(|path| append_suffix(cwd.join(path)))
                .into_iter()
                .collect(),
            LocationBase::EnvList(key) => getenv(key)
                .into_iter()
                .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
                .filter(|path| !path.as_os_str().is_empty())
                .map(|path| append_suffix(cwd.join(path)))
                .collect(),
            LocationBase::UnixEndpoint(key) => getenv(key)
                .as_deref()
                .and_then(unix_endpoint)
                .map(Path::to_path_buf)
                .into_iter()
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoginPlace {
    pub default: Location,
    pub overrides: &'static [Location],
    /// Upstream documentation or implementation locating this store.
    pub source: &'static str,
}

impl LoginPlace {
    pub fn locations(&self) -> impl Iterator<Item = Location> + '_ {
        std::iter::once(self.default).chain(self.overrides.iter().copied())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServicePlace {
    Socket(Location),
    SocketDirectory(Location),
    Key(Location),
    /// A named file immediately inside each child directory of `parent`.
    KeyInChildren {
        parent: Location,
        file: &'static str,
    },
    /// Machine sockets can be generated with per-machine names.
    SocketInChildren {
        parent: Location,
        file: &'static str,
    },
}

impl ServicePlace {
    pub fn is_socket(&self) -> bool {
        matches!(
            self,
            Self::Socket(_) | Self::SocketDirectory(_) | Self::SocketInChildren { .. }
        )
    }
}
