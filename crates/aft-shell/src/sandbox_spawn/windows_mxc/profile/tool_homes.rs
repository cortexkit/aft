use aft_base::pinned_dir::PinnedDir;
use std::ffi::OsString;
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
        suffix: "",
        fallback_key: "",
        fallback_suffix: ".rustup",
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
        suffix: "",
        fallback_key: "",
        fallback_suffix: ".gradle",
    },
    ToolHome {
        key: "MAVEN_USER_HOME",
        suffix: "",
        fallback_key: "",
        fallback_suffix: ".m2",
    },
];

const LOCAL_FALLBACK: &[(&str, &str)] = &[
    ("LOCALAPPDATA", "AppData/Local"),
    ("BUN_INSTALL", ".bun"),
    ("GOPATH", "go"),
];

pub(super) fn approved(home: &Path, getenv: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    TOOLS
        .iter()
        .map(|tool| resolve_one(tool, home, &getenv))
        .filter_map(|cache| {
            let path = cache.path();
            if home.starts_with(&path) {
                return None;
            }
            // Direct overrides can name any directory. Keep existing grants,
            // but only create the fixed cache suffixes, never an override itself.
            if !path.is_dir()
                && (cache.suffix.is_empty()
                    || PinnedDir::ensure_owned_descendant(&cache.parent, Path::new(cache.suffix))
                        .is_err())
            {
                return None;
            }
            Some(path)
        })
        .collect()
}

pub(crate) fn environment_keys() -> impl Iterator<Item = &'static str> {
    TOOLS
        .iter()
        .flat_map(|tool| [tool.key, tool.fallback_key])
        .filter(|key| !key.is_empty())
}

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

pub(crate) fn cargo_read_paths(home: &Path, override_home: Option<OsString>) -> [PathBuf; 3] {
    let cargo = absolute(override_home).unwrap_or_else(|| home.join(".cargo"));
    ["bin", "config", "config.toml"].map(|path| cargo.join(path))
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
    fn mxc_tool_homes_skip_blocked_and_redirected_cache_creation() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("account");
        let local = home.join("local-data");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(local.join("pip"), b"not a directory").unwrap();
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(local.join("pnpm"))
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let caches = approved(&home, |key| {
            (key == "LOCALAPPDATA").then(|| local.clone().into())
        });
        assert!(caches.contains(&local.join("npm-cache")));
        assert!(!caches.contains(&local.join("pip/Cache")));
        assert!(!caches.contains(&local.join("pnpm/store")));
        assert!(!elsewhere.join("store").exists());
    }

    #[test]
    fn mxc_tool_homes_resolve_the_expected_cache_roots() {
        let home = Path::new(r"C:\Home");
        let custom = Path::new(r"D:\Cache");
        let defaults = [
            ".cargo/registry",
            ".cargo/git",
            ".rustup",
            "AppData/Local/npm-cache",
            "AppData/Local/pnpm/store",
            "AppData/Local/Yarn/Cache",
            ".bun/install/cache",
            "AppData/Local/pip/Cache",
            "AppData/Local/uv/cache",
            "AppData/Local/go-build",
            "go/pkg/mod",
            ".nuget/packages",
            ".gradle",
            ".m2",
        ];
        assert_eq!(TOOLS.len(), defaults.len());
        for (i, (tool, default)) in TOOLS.iter().zip(defaults).enumerate() {
            assert_eq!(
                resolve_one(tool, home, &|_| None).path(),
                home.join(default),
                "{}",
                tool.key
            );
            let expected = match i {
                0 => custom.join("registry"),
                1 => custom.join("git"),
                _ => custom.to_path_buf(),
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
