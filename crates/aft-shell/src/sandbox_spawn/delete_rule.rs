//! Select the paths protected from deletion at the Balanced (`credentials`) level.

use aft_base::config::SandboxMode;
use aft_db::access_policy::AccessDecision;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeleteRule {
    pub within: Vec<PathBuf>,
    pub allow: Vec<PathBuf>,
    pub hidden_in: Vec<PathBuf>,
    pub deny: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum System {
    Macos,
    Linux,
    Windows,
}

pub(super) struct Roots<'a> {
    pub home: &'a Path,
    pub projects: &'a [PathBuf],
    /// Explicit write grants, not broad writable territory inherited from the level.
    pub writable: &'a [PathBuf],
    /// Additional known personal directories, including redirected ones.
    pub personal: &'a [PathBuf],
}

const TOOL_DIRS: &[&str] = &[
    "go",
    "snap",
    "miniconda3",
    "anaconda3",
    "miniforge3",
    "mambaforge",
    "Android/Sdk",
    "perl5",
    "R",
    "node_modules",
];
const TOOL_ENV: &[&str] = &["GOPATH", "GOMODCACHE", "ANDROID_HOME", "CONDA_PREFIX"];

impl DeleteRule {
    pub(super) fn for_command(
        mode: SandboxMode,
        outside: AccessDecision,
        system: System,
        roots: Roots<'_>,
        env: impl Fn(&str) -> Option<OsString>,
        resolve: impl Fn(&Path) -> Option<PathBuf>,
    ) -> Option<Self> {
        if !super::level_policy::protects_outside_project_changes(mode, &outside) {
            return None;
        }
        let Roots {
            home,
            projects,
            writable,
            personal,
        } = roots;
        let mut within = vec![home.to_path_buf()];
        let mut allow = projects.iter().chain(writable).cloned().collect::<Vec<_>>();
        allow.extend(TOOL_DIRS.iter().map(|name| home.join(name)));
        let mut deny = Vec::new();
        match system {
            System::Macos => {
                // Paths into the boot volume resolve outside this mount directory.
                within.push(PathBuf::from("/Volumes"));
                allow.push(home.join("Library"));
                deny.extend([
                    home.join("Library/Mobile Documents"),
                    home.join("Library/CloudStorage"),
                ]);
            }
            System::Linux => within.extend(["/media", "/mnt", "/run/media"].map(PathBuf::from)),
            System::Windows => allow.push(home.join("AppData")),
        }
        let mut personal = personal.iter().chain(&deny).cloned().collect::<Vec<_>>();
        personal.extend(personal_names(system).iter().map(|name| home.join(name)));
        if system == System::Windows {
            personal.extend(
                ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
                    .into_iter()
                    .filter_map(&env)
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute()),
            );
        }
        let eligible = |path: &Path| {
            path.is_absolute()
                && system.strictly_under(path, home)
                && !projects.iter().any(|project| system.under(project, path))
                && !personal
                    .iter()
                    .any(|folder| system.under(path, folder) || system.under(folder, path))
                && !(system == System::Windows && is_onedrive_child(path, home))
        };
        for &key in TOOL_ENV {
            let Some(value) = env(key) else { continue };
            let paths = if key == "GOPATH" {
                std::env::split_paths(&value).collect()
            } else {
                vec![value.into()]
            };
            // Check the spelling before resolving: an operator override must
            // not open a personal folder through an alias, or probe a cloud root.
            allow.extend(
                paths
                    .into_iter()
                    .filter(|path| eligible(path))
                    .filter_map(|path| resolve(&path))
                    .filter(|path| eligible(path)),
            );
        }
        allow.sort_unstable();
        allow.dedup();
        Some(Self {
            within,
            allow,
            hidden_in: vec![home.to_path_buf()],
            deny,
        })
    }
}

impl System {
    fn under(self, path: &Path, root: &Path) -> bool {
        if self != System::Windows {
            return path.starts_with(root);
        }
        #[cfg(windows)]
        {
            aft_base::policy_path::contains_resolved(path, root)
        }
        #[cfg(not(windows))]
        {
            let mut path = path.components();
            root.components().all(|expected| {
                path.next().is_some_and(|actual| {
                    actual
                        .as_os_str()
                        .eq_ignore_ascii_case(expected.as_os_str())
                })
            })
        }
    }

    fn strictly_under(self, path: &Path, root: &Path) -> bool {
        self.under(path, root) && !self.under(root, path)
    }
}

fn personal_names(system: System) -> &'static [&'static str] {
    match system {
        System::Macos => &[
            "Desktop",
            "Documents",
            "Downloads",
            "Movies",
            "Music",
            "Pictures",
            "Public",
        ],
        System::Linux => &[
            "Desktop",
            "Documents",
            "Downloads",
            "Music",
            "Pictures",
            "Public",
            "Templates",
            "Videos",
        ],
        System::Windows => &[
            "Desktop",
            "Documents",
            "Downloads",
            "Music",
            "Pictures",
            "Videos",
            "Favorites",
            "Contacts",
            "Saved Games",
            "Links",
            "Searches",
            "3D Objects",
        ],
    }
}

fn is_onedrive_child(path: &Path, home: &Path) -> bool {
    // `under` has already checked the prefix (including drive aliases/case).
    path.components()
        .nth(home.components().count())
        .is_some_and(|name| {
            let name = name.as_os_str().to_string_lossy().to_ascii_lowercase();
            name == "onedrive" || name.starts_with("onedrive - ")
        })
}

#[cfg(test)]
mod tests;
