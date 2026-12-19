use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::Path;

use crate::tables::{Host, ServerSpec, SERVERS};

const MAX_DIRS: usize = 200;
const MAX_DEPTH: usize = 4;
const NOISE_DIRS: &[&str] = &[
    ".git",
    ".next",
    ".venv",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
];

#[derive(Debug, Default)]
pub struct Discovery {
    pub supported: Vec<&'static ServerSpec>,
    /// Relevant servers with no host asset. The coordinator can log these
    /// without ever scheduling them or suppressing their missing-binary warnings.
    pub unsupported: Vec<&'static ServerSpec>,
}

pub fn discover(root: &Path, host: Option<Host>) -> Discovery {
    let dependencies = fs::read(root.join("package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let mut discovery = Discovery::default();
    let mut extensions = None;
    for spec in SERVERS {
        if spec
            .root_markers
            .iter()
            .any(|marker| root.join(marker).exists())
            || dependencies.as_ref().is_some_and(|pkg| {
                ["dependencies", "devDependencies", "peerDependencies"]
                    .iter()
                    .filter_map(|field| pkg.get(field)?.as_object())
                    .any(|deps| {
                        spec.package_json_deps
                            .iter()
                            .any(|name| deps.contains_key(*name))
                    })
            })
            || spec.extensions.iter().any(|ext| {
                extensions
                    .get_or_insert_with(|| walk_extensions(root))
                    .contains(ext)
            })
        {
            if spec.supports(host) {
                discovery.supported.push(spec);
            } else {
                discovery.unsupported.push(spec);
            }
        }
    }
    discovery
}

fn walk_extensions(root: &Path) -> HashSet<&'static str> {
    let mut wanted: HashSet<_> = SERVERS
        .iter()
        .flat_map(|spec| spec.extensions.iter().copied())
        .collect();
    let mut found = HashSet::new();
    let mut queue = VecDeque::from([(root.to_path_buf(), 0)]);
    // Count the root and every attempted read, including unreadable folders.
    let mut queued = 1;
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() {
                if depth < MAX_DEPTH
                    && queued < MAX_DIRS
                    && !NOISE_DIRS
                        .iter()
                        .any(|noise| name.eq_ignore_ascii_case(noise))
                {
                    queue.push_back((entry.path(), depth + 1));
                    queued += 1;
                }
            } else if kind.is_file() {
                // For discovery, a leading dot alone also starts an extension
                // (e.g. `.dockerfile`), unlike Path::extension.
                if let Some((_, ext)) = name.rsplit_once('.') {
                    if let Some(ext) = wanted.take(ext.to_ascii_lowercase().as_str()) {
                        found.insert(ext);
                        if wanted.is_empty() {
                            return found;
                        }
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(root: &Path, name: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    #[test]
    fn root_markers_and_root_package_json_dependency_maps_are_additive() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "pyproject.toml");
        fs::write(
            root.path().join("package.json"),
            r#"{
            "dependencies": {"@vue/runtime-core": "1"},
            "devDependencies": {"astro": "2"},
            "peerDependencies": {"@sveltejs/kit": "3"}
        }"#,
        )
        .unwrap();
        let discover_ids = || {
            discover(root.path(), None)
                .supported
                .iter()
                .map(|spec| spec.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            discover_ids(),
            [
                "typescript",
                "typescript-sdk",
                "python",
                "vue",
                "astro",
                "svelte",
                "biome"
            ]
        );
        fs::write(root.path().join("package.json"), "not JSON").unwrap();
        assert_eq!(
            discover_ids(),
            ["typescript", "typescript-sdk", "python", "biome"]
        );
        assert!(discover(&root.path().join("missing"), None)
            .supported
            .is_empty());
    }

    #[test]
    fn walk_folds_case_skips_noise_and_checks_depth_four_but_not_five() {
        let root = tempfile::tempdir().unwrap();
        for dir in NOISE_DIRS {
            put(
                root.path(),
                &format!("{}/ignored.TS", dir.to_ascii_uppercase()),
            );
        }
        put(root.path(), "one/two/three/four/active.PYI");
        put(root.path(), "one/two/three/four/five/too-deep.VUE");
        put(root.path(), "one/.DOCKERFILE");
        assert_eq!(
            walk_extensions(root.path()),
            HashSet::from(["pyi", "dockerfile"])
        );
    }

    #[test]
    fn walk_visits_only_the_first_two_hundred_folders_in_breadth_first_order() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..10 {
            put(root.path(), &format!("level1-{n}/shallow.PY"));
            for m in 0..20 {
                put(
                    root.path(),
                    &format!("level1-{n}/level2-{m}/level3/missed.TS"),
                );
            }
        }
        // All depth-1 folders count first; the budget expires amid depth 2,
        // so none of the depth-3 TypeScript files can be seen, in any dir order.
        assert_eq!(walk_extensions(root.path()), HashSet::from(["py"]));
    }

    #[test]
    fn relevant_github_servers_without_host_assets_are_reported_but_not_selected() {
        let root = tempfile::tempdir().unwrap();
        for file in [
            "code.CXX",
            "build.zig",
            "main.lua",
            "paper.typ",
            "paper.tex",
            "app.py",
        ] {
            put(root.path(), file);
        }
        let arm_linux = discover(root.path(), Host::from_os_arch("linux", "aarch64"));
        assert_eq!(
            arm_linux
                .unsupported
                .iter()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            ["clangd"]
        );
        assert_eq!(
            arm_linux
                .supported
                .iter()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            ["python", "lua-ls", "zls", "tinymist", "texlab"]
        );
        let unknown_host = discover(root.path(), Host::from_os_arch("linux", "powerpc64"));
        assert_eq!(
            unknown_host
                .unsupported
                .iter()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            ["clangd", "lua-ls", "zls", "tinymist", "texlab"]
        );
        assert_eq!(
            unknown_host
                .supported
                .iter()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            ["python"]
        );
    }
}
