use aft_base::pinned_dir::PinnedDir;
use aft_base::policy_path::contains_resolved;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

// Some tools accept a direct cache override and others configure a parent
// directory. Keeping the suffix in the table prevents granting the parent
// instead of the cache, particularly for Cargo's credential-bearing home.
struct ToolHome {
    key: &'static str,
    suffix: &'static str,
    fallback_key: &'static str,
    fallback_suffix: &'static str,
}

const TOOLS: &[ToolHome] = &[
    ToolHome {
        key: "CARGO_HOME",
        suffix: "registry",
        fallback_key: "",
        fallback_suffix: ".cargo/registry",
    },
    ToolHome {
        key: "CARGO_HOME",
        suffix: "git",
        fallback_key: "",
        fallback_suffix: ".cargo/git",
    },
    ToolHome {
        key: "RUSTUP_HOME",
        suffix: "downloads",
        fallback_key: "",
        fallback_suffix: ".rustup/downloads",
    },
    ToolHome {
        key: "RUSTUP_HOME",
        suffix: "tmp",
        fallback_key: "",
        fallback_suffix: ".rustup/tmp",
    },
    ToolHome {
        key: "npm_config_cache",
        suffix: "",
        fallback_key: "LOCALAPPDATA",
        fallback_suffix: "npm-cache",
    },
    ToolHome {
        key: "PNPM_STORE_DIR",
        suffix: "",
        fallback_key: "LOCALAPPDATA",
        fallback_suffix: "pnpm/store",
    },
    ToolHome {
        key: "YARN_CACHE_FOLDER",
        suffix: "",
        fallback_key: "LOCALAPPDATA",
        fallback_suffix: "Yarn/Cache",
    },
    ToolHome {
        key: "BUN_INSTALL_CACHE_DIR",
        suffix: "",
        fallback_key: "BUN_INSTALL",
        fallback_suffix: "install/cache",
    },
    ToolHome {
        key: "PIP_CACHE_DIR",
        suffix: "",
        fallback_key: "LOCALAPPDATA",
        fallback_suffix: "pip/Cache",
    },
    ToolHome {
        key: "UV_CACHE_DIR",
        suffix: "",
        fallback_key: "LOCALAPPDATA",
        fallback_suffix: "uv/cache",
    },
    ToolHome {
        key: "GOCACHE",
        suffix: "",
        fallback_key: "LOCALAPPDATA",
        fallback_suffix: "go-build",
    },
    ToolHome {
        key: "GOMODCACHE",
        suffix: "",
        fallback_key: "GOPATH",
        fallback_suffix: "pkg/mod",
    },
    ToolHome {
        key: "NUGET_PACKAGES",
        suffix: "",
        fallback_key: "",
        fallback_suffix: ".nuget/packages",
    },
    ToolHome {
        key: "GRADLE_USER_HOME",
        suffix: "caches",
        fallback_key: "",
        fallback_suffix: ".gradle/caches",
    },
    ToolHome {
        key: "MAVEN_USER_HOME",
        suffix: "repository",
        fallback_key: "",
        fallback_suffix: ".m2/repository",
    },
];

const LOCAL_FALLBACK: &[(&str, &str)] = &[
    ("LOCALAPPDATA", "AppData/Local"),
    ("BUN_INSTALL", ".bun"),
    ("GOPATH", "go"),
];

pub(super) fn approved(home: &Path, getenv: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let resolved_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    TOOLS
        .iter()
        .map(|tool| resolve_one(tool, home, &getenv))
        .filter_map(|cache| {
            let path = cache.path();
            if contains_resolved(home, &path) {
                return None;
            }
            // A junction in a fixed cache path must not turn a narrow write
            // grant into a grant on whatever directory it points to.
            match cache.open() {
                Ok(_) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        && !cache.suffix.is_empty()
                        && create_cache(&cache.parent, Path::new(cache.suffix)) => {}
                Err(_) => return None,
            }
            let resolved = path.canonicalize().ok()?;
            (!contains_resolved(&resolved_home, &resolved)).then_some(path)
        })
        .collect()
}

#[cfg(windows)]
fn create_cache(parent: &Path, suffix: &Path) -> bool {
    PinnedDir::ensure_owned_descendant(parent, suffix).is_ok()
}

#[cfg(all(test, not(windows)))]
fn create_cache(_parent: &Path, _suffix: &Path) -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn environment_keys() -> impl Iterator<Item = &'static str> {
    TOOLS
        .iter()
        .flat_map(|tool| [tool.key, tool.fallback_key])
        .filter(|key| !key.is_empty())
}

#[cfg(windows)]
pub(crate) fn credential_paths(
    home: &Path,
    getenv: impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let maven = absolute(getenv("MAVEN_USER_HOME")).unwrap_or_else(|| home.join(".m2"));
    let gradle = absolute(getenv("GRADLE_USER_HOME")).unwrap_or_else(|| home.join(".gradle"));
    let appdata = absolute(getenv("APPDATA")).unwrap_or_else(|| home.join("AppData/Roaming"));
    vec![
        maven.join("settings.xml"),
        maven.join("settings-security.xml"),
        gradle.join("gradle.properties"),
        appdata.join("NuGet/NuGet.Config"),
        home.join(".yarnrc.yml"),
    ]
}

#[cfg(windows)]
pub(super) fn cargo_home(home: &Path, override_home: Option<OsString>) -> PathBuf {
    absolute(override_home).unwrap_or_else(|| home.join(".cargo"))
}

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

struct ToolCache {
    parent: PathBuf,
    suffix: &'static str,
}

impl ToolCache {
    fn path(&self) -> PathBuf {
        if self.suffix.is_empty() {
            self.parent.clone()
        } else {
            self.parent.join(self.suffix)
        }
    }

    fn open(&self) -> io::Result<PinnedDir> {
        let mut dir = PinnedDir::open(&self.parent)?;
        for component in Path::new(self.suffix).components() {
            dir = dir.open_dir_at(component.as_os_str())?;
        }
        Ok(dir)
    }
}

fn resolve_one(
    tool: &ToolHome,
    home: &Path,
    getenv: &impl Fn(&str) -> Option<OsString>,
) -> ToolCache {
    if let Some(parent) = absolute(getenv(tool.key)) {
        return ToolCache {
            parent,
            suffix: tool.suffix,
        };
    }
    let parent = (!tool.fallback_key.is_empty())
        .then(|| {
            let value = getenv(tool.fallback_key);
            if tool.fallback_key == "GOPATH" {
                value
                    .as_deref()
                    .and_then(|value| std::env::split_paths(value).next())
                    .filter(|path| path.is_absolute())
            } else {
                absolute(value)
            }
        })
        .flatten()
        .unwrap_or_else(|| {
            LOCAL_FALLBACK
                .iter()
                .find(|(key, _)| *key == tool.fallback_key)
                .map_or_else(|| home.to_path_buf(), |(_, path)| home.join(path))
        });
    ToolCache {
        parent,
        suffix: tool.fallback_suffix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mxc_tool_home_profile_does_not_grant_installed_tools_or_startup_files() {
        use crate::access_policy::AccessPolicy;
        use crate::config::Config;
        use aft_base::policy_path::contains_resolved;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("account");
        let checkout = base.join("checkout");
        let scratch = base.join("scratch");
        for dir in [&home, &checkout, &scratch] {
            std::fs::create_dir(dir).unwrap();
        }
        let access = AccessPolicy::from_config(
            &Config::default(),
            &base.join("storage"),
            vec![checkout],
            &home,
        );
        let mut writable_controls = Vec::new();
        for overrides in [false, true] {
            let rustup = home.join(if overrides {
                "rustup-override"
            } else {
                ".rustup"
            });
            let gradle = home.join(if overrides {
                "gradle-override"
            } else {
                ".gradle"
            });
            let maven = home.join(if overrides { "maven-override" } else { ".m2" });
            let allowed = [
                rustup.join("downloads"),
                rustup.join("tmp"),
                gradle.join("caches"),
                maven.join("repository"),
            ];
            let controls = [
                rustup.join("toolchains/stable/bin/rustc.exe"),
                gradle.join("init.d/startup.gradle"),
                gradle.join("wrapper/dists/gradle/bin/gradle.bat"),
                maven.join("settings.xml"),
            ];
            for path in &allowed {
                std::fs::create_dir_all(path).unwrap();
            }
            for path in &controls {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"operator file").unwrap();
            }
            let caches = approved(&home, |key| {
                if !overrides {
                    return None;
                }
                match key {
                    "RUSTUP_HOME" => Some(rustup.clone().into()),
                    "GRADLE_USER_HOME" => Some(gradle.clone().into()),
                    "MAVEN_USER_HOME" => Some(maven.clone().into()),
                    _ => None,
                }
            });
            let profile = access
                .compile_shell(scratch.clone(), caches, Vec::new())
                .unwrap();
            let roots = profile.write_allow_roots();
            let writable = |path: &Path| roots.iter().any(|root| contains_resolved(path, root));
            assert!(allowed.iter().all(|path| writable(path)), "{roots:?}");
            writable_controls.extend(controls.into_iter().filter(|path| writable(path)));
        }
        assert!(
            writable_controls.is_empty(),
            "writable tool control files: {writable_controls:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn mxc_tool_homes_create_missing_default_caches() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap().join("account");
        let local = home.join("local-data");
        std::fs::create_dir_all(&local).unwrap();
        let expected = [
            local.join("npm-cache"),
            local.join("pnpm/store"),
            local.join("pip/Cache"),
            home.join(".cargo/registry"),
            home.join(".cargo/git"),
        ];
        assert!(expected.iter().all(|path| !path.exists()));

        let caches = approved(&home, |key| {
            (key == "LOCALAPPDATA").then(|| local.clone().into())
        });
        for path in expected {
            assert!(path.is_dir(), "cache was not created: {}", path.display());
            assert!(caches.contains(&path));
        }
        for parent in [local.clone(), local.join("pnpm"), home.join(".cargo")] {
            assert!(!caches.contains(&parent));
        }
    }

    #[test]
    fn mxc_tool_homes_do_not_create_direct_overrides_or_missing_parents() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("account");
        std::fs::create_dir(&home).unwrap();
        let custom = temp.path().join("custom");
        let local = home.join("missing-local-data");
        let cargo = home.join("missing-cargo-home");
        let env = |key: &str| match key {
            "npm_config_cache" => Some(custom.clone().into()),
            "LOCALAPPDATA" => Some(local.clone().into()),
            "CARGO_HOME" => Some(cargo.clone().into()),
            _ => None,
        };

        let caches = approved(&home, env);
        assert!(!caches.contains(&custom));
        assert!(!custom.exists());
        assert!(!local.exists());
        assert!(!cargo.exists());

        std::fs::create_dir(&custom).unwrap();
        assert!(approved(&home, env).contains(&custom));
    }

    #[test]
    fn mxc_tool_homes_skip_blocked_and_redirected_caches() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("account");
        let local = home.join("local-data");
        let elsewhere = home.join(".rustup/toolchains/stable");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(local.join("pip"), b"not a directory").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&elsewhere, local.join("pnpm")).unwrap();
        #[cfg(windows)]
        link_test_directory(&elsewhere, &local.join("pnpm"));

        let env = |key: &str| (key == "LOCALAPPDATA").then(|| local.clone().into());
        let caches = approved(&home, env);
        assert!(!caches.contains(&local.join("pip/Cache")));
        assert!(!caches.contains(&local.join("pnpm/store")));
        assert!(!elsewhere.join("store").exists());

        std::fs::create_dir(elsewhere.join("store")).unwrap();
        assert!(!approved(&home, env).contains(&local.join("pnpm/store")));
    }

    #[cfg(windows)]
    fn link_test_directory(target: &Path, link: &Path) {
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(crate::windows_path::normalize_windows_path(link))
            .arg(crate::windows_path::normalize_windows_path(target))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(windows)]
    #[test]
    fn mxc_tool_homes_resolve_the_expected_cache_roots() {
        let home = Path::new(r"C:\Home");
        let custom = Path::new(r"D:\Cache");
        let defaults = [
            ".cargo/registry",
            ".cargo/git",
            ".rustup/downloads",
            ".rustup/tmp",
            "AppData/Local/npm-cache",
            "AppData/Local/pnpm/store",
            "AppData/Local/Yarn/Cache",
            ".bun/install/cache",
            "AppData/Local/pip/Cache",
            "AppData/Local/uv/cache",
            "AppData/Local/go-build",
            "go/pkg/mod",
            ".nuget/packages",
            ".gradle/caches",
            ".m2/repository",
        ];
        assert_eq!(TOOLS.len(), defaults.len());
        let override_suffixes = [
            "registry",
            "git",
            "downloads",
            "tmp",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "caches",
            "repository",
        ];
        for ((tool, default), override_suffix) in TOOLS.iter().zip(defaults).zip(override_suffixes)
        {
            assert_eq!(
                resolve_one(tool, home, &|_| None).path(),
                home.join(default),
                "{}",
                tool.key
            );
            let expected = if override_suffix.is_empty() {
                custom.to_path_buf()
            } else {
                custom.join(override_suffix)
            };
            assert_eq!(
                resolve_one(tool, home, &|key| (key == tool.key).then(|| custom.into())).path(),
                expected,
                "{}",
                tool.key
            );
        }
    }
}
