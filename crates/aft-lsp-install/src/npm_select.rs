use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub const NO_NPM: &str = "npm not found on PATH or known locations";
pub const CUTOFF_FAILED: &str = "probe failed: cannot verify publication-cutoff support";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NpmCandidate {
    pub command: PathBuf,
    pub bin_dir: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedNpm {
    pub command: PathBuf,
    pub bin_dir: PathBuf,
    pub cli: Option<PathBuf>,
}

pub fn refusal(command: &Path, reason: &str) -> String {
    format!("AFT can't install language servers with the npm at {} ({reason}). Put a real npm 7 or newer first on PATH; pinning a server version won't help.", command.display())
}

/// Verify package identity before either pinned or publication-filtered installs.
pub fn select(
    candidates: &[NpmCandidate],
    cancelled: impl Fn() -> bool,
) -> Result<SelectedNpm, String> {
    let Some((preferred, fallback)) = candidates.split_first() else {
        return Err(NO_NPM.into());
    };
    let mut seen = HashSet::new();
    let mut preferred_reason = String::new();
    for candidate in std::iter::once(preferred).chain(fallback) {
        if cancelled() {
            return Err(refusal(
                &preferred.command,
                "probe failed: installation aborted",
            ));
        }
        if !seen.insert(&candidate.command) {
            continue;
        }
        let result = genuine(candidate);
        if cancelled() {
            return Err(refusal(
                &preferred.command,
                "probe failed: installation aborted",
            ));
        }
        match result {
            Ok(npm) => return Ok(npm),
            Err(reason) if candidate.command == preferred.command => preferred_reason = reason,
            Err(_) => {}
        }
    }
    Err(refusal(&preferred.command, &preferred_reason))
}

fn genuine(candidate: &NpmCandidate) -> Result<SelectedNpm, String> {
    let executable = candidate
        .command
        .canonicalize()
        .map_err(|error| format!("probe failed: {error}"))?;
    let parent = executable
        .parent()
        .ok_or("not npm: no matching npm package manifest and CLI")?;
    let windows_shim = extension_is(&executable, &["cmd", "bat"]);
    if windows_shim {
        let root = parent.join("node_modules/npm");
        if let Some((manifest, cli)) = manifest_cli(&root) {
            return verify(candidate, &manifest, cli, true);
        }
    } else {
        for root in parent.ancestors() {
            if let Some((manifest, cli)) = manifest_cli(root) {
                if cli != executable {
                    return Err("not npm: command is not npm's declared CLI".into());
                }
                return verify(candidate, &manifest, cli, false);
            }
        }
    }
    Err("not npm: no matching npm package manifest and CLI".into())
}

fn manifest_cli(root: &Path) -> Option<(Value, PathBuf)> {
    let manifest: Value =
        serde_json::from_slice(&fs::read(root.join("package.json")).ok()?).ok()?;
    if manifest.get("name")?.as_str()? != "npm" {
        return None;
    }
    let bin = manifest.get("bin")?;
    let declared = bin.as_str().or_else(|| bin.get("npm")?.as_str())?;
    let cli = root.join(declared).canonicalize().ok()?;
    cli.is_file().then_some((manifest, cli))
}

fn verify(
    candidate: &NpmCandidate,
    manifest: &Value,
    cli: PathBuf,
    shim: bool,
) -> Result<SelectedNpm, String> {
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let major =
        version_major(version).ok_or("probe failed: npm manifest has an unknown version")?;
    if major < 7 {
        return Err(format!("old npm: {version} (requires npm 7 or newer)"));
    }
    if shim || (cfg!(windows) && extension_is(&cli, &["js", "cjs", "mjs"])) {
        let node = candidate.bin_dir.join("node.exe");
        if !node.is_file() {
            return Err("probe failed: adjacent Node is missing".into());
        }
        return Ok(SelectedNpm {
            command: node,
            bin_dir: candidate.bin_dir.clone(),
            cli: Some(cli),
        });
    }
    Ok(SelectedNpm {
        command: cli,
        bin_dir: candidate.bin_dir.clone(),
        cli: None,
    })
}

fn extension_is(path: &Path, values: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| values.iter().any(|value| ext.eq_ignore_ascii_case(value)))
}

pub(crate) fn version_major(version: &str) -> Option<u64> {
    let (major, tail) = version.split_once('.')?;
    let (minor, patch) = tail.split_once('.')?;
    if [major, minor, patch]
        .into_iter()
        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        major.parse().ok()
    } else {
        None
    }
}

/// Ordered discovery for native AFT. A coordinator can keep this list or inject
/// an explicit list (including an empty one) instead.
pub fn npm_candidates() -> Vec<NpmCandidate> {
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let mut dirs: Vec<_> = env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        .filter(|p| p.is_absolute())
        .collect();
    if let Some(dir) = dirs
        .iter()
        .find(|dir| {
            dir.join(if cfg!(windows) { "node.exe" } else { "node" })
                .is_file()
        })
        .cloned()
    {
        dirs.push(dir);
    }
    dirs.extend(known_dirs(npm));
    let mut seen = HashSet::new();
    dirs.into_iter()
        .filter(|dir| seen.insert(dir.clone()))
        .flat_map(|bin_dir| {
            [
                bin_dir.join(npm),
                bin_dir.join("node_modules/npm/bin/npm-cli.js"),
                bin_dir.join("../lib/node_modules/npm/bin/npm-cli.js"),
            ]
            .into_iter()
            .filter(|path| path.is_file())
            .map(move |command| NpmCandidate {
                command,
                bin_dir: bin_dir.clone(),
            })
        })
        .collect()
}

fn known_dirs(npm: &str) -> Vec<PathBuf> {
    let dir = |name| {
        env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        return [
            Some(
                dir("ProgramFiles")
                    .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
                    .join("nodejs"),
            ),
            dir("APPDATA").map(|path| path.join("npm")),
            dir("LOCALAPPDATA").map(|path| path.join("Volta/bin")),
            dir("NVM_SYMLINK"),
        ]
        .into_iter()
        .flatten()
        .collect();
    }
    let mut dirs: Vec<_> = dir("NVM_BIN").into_iter().collect();
    let home = dirs::home_dir();
    if let Some(home) = &home {
        for location in [
            ".nvm/versions/node",
            ".local/share/mise/installs/node",
            ".asdf/installs/nodejs",
        ] {
            dirs.extend(highest_node_bin(&home.join(location), npm));
        }
        dirs.extend([home.join(".volta/bin"), home.join(".asdf/shims")]);
    }
    if cfg!(target_os = "macos") {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    } else {
        dirs.extend(["/usr/local/bin", "/usr/bin"].map(PathBuf::from));
        dirs.extend(home.map(|home| home.join(".local/bin")));
    }
    dirs
}

fn highest_node_bin(root: &Path, npm: &str) -> Option<PathBuf> {
    fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let bin = entry.path().join("bin");
            let version: Vec<_> = name
                .trim_start_matches('v')
                .split('.')
                .map(|segment| {
                    let digits: String = segment.chars().take_while(char::is_ascii_digit).collect();
                    digits.parse::<i64>().unwrap_or(-1)
                })
                .collect();
            bin.join(npm).is_file().then_some((version, name, bin))
        })
        .max()
        .map(|(_, _, bin)| bin)
}

pub(crate) fn prepend_path(dir: &Path) -> Option<OsString> {
    env::join_paths(
        std::iter::once(dir.to_owned())
            .chain(env::var_os("PATH").iter().flat_map(env::split_paths)),
    )
    .ok()
}
