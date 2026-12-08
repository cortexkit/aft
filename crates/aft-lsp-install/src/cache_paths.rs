use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::tables::{GithubSpec, Layout, Platform};
use crate::version::strip_tag_v;

pub const INSTALLED_FILE: &str = ".aft-installed";
pub const FAILED_FILE: &str = ".aft-install-failed.json";
pub const VERSION_CHECK_FILE: &str = ".aft-version-check";
pub const INSTALL_LOCK_FILE: &str = ".aft-installing";
pub const INSTALL_GUARD_FILE: &str = ".aft-installing.guard";

pub fn cache_root() -> Option<PathBuf> {
    resolve_cache_root(cfg!(windows), |name| std::env::var_os(name), dirs::home_dir)
}

/// Separate the environment and OS home lookup so tests can cover Windows
/// precedence on POSIX (and vice versa) without changing the environment.
pub fn resolve_cache_root(
    windows: bool,
    env: impl Fn(&str) -> Option<OsString>,
    os_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let path = |name| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(root) = path("AFT_CACHE_DIR") {
        return Some(root);
    }
    let base = if windows {
        path("LOCALAPPDATA")
            .or_else(|| path("APPDATA"))
            .or_else(|| {
                path("USERPROFILE")
                    .or_else(|| path("HOME"))
                    .or_else(os_home)
                    .map(|home| home.join("AppData").join("Local"))
            })
    } else {
        path("XDG_CACHE_HOME").or_else(|| {
            path("HOME")
                .or_else(os_home)
                .map(|home| home.join(".cache"))
        })
    };
    base.map(|path| path.join("aft"))
}

/// JavaScript's encodeURIComponent on a UTF-8 cache key.
pub fn encode_cache_key(key: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}

#[derive(Clone, Debug)]
pub struct CachePaths {
    root: PathBuf,
}

impl CachePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn packages(&self) -> PathBuf {
        self.root.join("lsp-packages")
    }

    pub fn binaries(&self) -> PathBuf {
        self.root.join("lsp-binaries")
    }

    /// `key` is a table entry's npm package name or GitHub owner/repo.
    pub fn package(&self, key: &str) -> PathBuf {
        self.packages().join(encode_cache_key(key))
    }

    pub fn version_check(&self, key: &str) -> PathBuf {
        self.package(key).join(VERSION_CHECK_FILE)
    }

    pub fn install_lock(&self, key: &str) -> PathBuf {
        self.package(key).join(INSTALL_LOCK_FILE)
    }

    pub fn install_guard(&self, key: &str) -> PathBuf {
        self.package(key).join(INSTALL_GUARD_FILE)
    }

    pub fn npm_bin(&self, package: &str) -> PathBuf {
        self.package(package).join("node_modules").join(".bin")
    }

    pub fn github(&self, id: &str) -> PathBuf {
        self.binaries().join(id)
    }

    pub fn github_bin(&self, id: &str) -> PathBuf {
        self.github(id).join("bin")
    }

    pub fn github_extracted(&self, id: &str) -> PathBuf {
        self.github(id).join("extracted")
    }

    /// Distribution installs expose the executable in place. A legacy record
    /// missing its distribution layout still refers to the copy under `bin`.
    pub fn github_binary(
        &self,
        id: &str,
        binary: &str,
        spec: GithubSpec,
        platform: Platform,
        installed_distribution_tag: Option<&str>,
    ) -> PathBuf {
        if spec.layout == Layout::Distribution {
            if let Some(version) = installed_distribution_tag.and_then(strip_tag_v) {
                return self
                    .github_extracted(id)
                    .join(spec.binary_in_archive(platform, binary, version));
            }
        }
        self.github_bin(id).join(platform.executable_name(binary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{server, InstallSource};

    #[test]
    fn resolves_cache_root_branches_without_process_environment() {
        let fixtures: &[(bool, &[(&str, &str)], &str)] = &[
            (
                true,
                &[("AFT_CACHE_DIR", "override"), ("LOCALAPPDATA", "ignored")],
                "override",
            ),
            (
                false,
                &[("AFT_CACHE_DIR", "override"), ("XDG_CACHE_HOME", "ignored")],
                "override",
            ),
            (
                true,
                &[
                    ("AFT_CACHE_DIR", ""),
                    ("LOCALAPPDATA", "local"),
                    ("APPDATA", "roaming"),
                ],
                "local/aft",
            ),
            (
                true,
                &[
                    ("LOCALAPPDATA", ""),
                    ("APPDATA", "roaming"),
                    ("USERPROFILE", "profile"),
                ],
                "roaming/aft",
            ),
            (
                true,
                &[
                    ("APPDATA", ""),
                    ("USERPROFILE", "profile"),
                    ("HOME", "ignored"),
                ],
                "profile/AppData/Local/aft",
            ),
            (
                true,
                &[("USERPROFILE", ""), ("HOME", "home")],
                "home/AppData/Local/aft",
            ),
            (
                true,
                &[("HOME", ""), ("XDG_CACHE_HOME", "ignored")],
                "os-home/AppData/Local/aft",
            ),
            (
                false,
                &[("XDG_CACHE_HOME", "xdg"), ("HOME", "ignored")],
                "xdg/aft",
            ),
            (
                false,
                &[("XDG_CACHE_HOME", ""), ("HOME", "home")],
                "home/.cache/aft",
            ),
            (
                false,
                &[
                    ("HOME", ""),
                    ("USERPROFILE", "ignored"),
                    ("LOCALAPPDATA", "ignored"),
                ],
                "os-home/.cache/aft",
            ),
        ];
        for &(windows, env, expected) in fixtures {
            let root = resolve_cache_root(
                windows,
                |name| {
                    env.iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| OsString::from(value))
                },
                || Some("os-home".into()),
            );
            assert_eq!(root.as_deref(), Some(Path::new(expected)), "{env:?}");
        }
        assert_eq!(resolve_cache_root(false, |_| None, || None), None);
        assert_eq!(resolve_cache_root(true, |_| None, || None), None);
    }

    #[test]
    fn cache_paths_keep_the_encoded_package_and_repo_layout() {
        let paths = CachePaths::new("cache");
        let clangd = server("clangd").unwrap();
        let InstallSource::Github(github) = clangd.source else {
            unreachable!()
        };
        assert_eq!(encode_cache_key("é /!-_.~*'()"), "%C3%A9%20%2F!-_.~*'()");
        assert_eq!(
            paths.npm_bin("@vue/language-server"),
            Path::new("cache/lsp-packages/%40vue%2Flanguage-server/node_modules/.bin")
        );
        assert_eq!(
            paths.version_check("@vue/language-server"),
            Path::new("cache/lsp-packages/%40vue%2Flanguage-server/.aft-version-check")
        );
        assert_eq!(
            paths.version_check(github.repo),
            Path::new("cache/lsp-packages/clangd%2Fclangd/.aft-version-check")
        );
        assert_eq!(
            paths.install_lock(github.repo),
            Path::new("cache/lsp-packages/clangd%2Fclangd/.aft-installing")
        );
        assert_eq!(
            paths.github_binary(clangd.id, clangd.binary, github, Platform::Windows, None),
            Path::new("cache/lsp-binaries/clangd/bin/clangd.exe")
        );
        assert_eq!(
            paths.github_binary(
                clangd.id,
                clangd.binary,
                github,
                Platform::Linux,
                Some("v21.1.0")
            ),
            Path::new("cache/lsp-binaries/clangd/extracted/clangd_21.1.0/bin/clangd")
        );
    }
}
