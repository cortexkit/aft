//! Read host registrations and npm manifests without running either host.

use super::{causes, finding, home_path, Finding, Severity};
use aft_base::{
    bounded_io::open_content_file, jsonc::strip_jsonc, subc_config::read_bounded_config,
};
use aft_db::db::FIRST_PLUGIN_VERSION_WITH_CURRENT_SCHEMA;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const OPENCODE: &str = "@cortexkit/aft-opencode";
const PI: &str = "@cortexkit/aft-pi";
const SETTINGS_LIMIT: usize = 1024 * 1024;

pub(super) fn check() -> impl Iterator<Item = Finding> {
    let home = std::env::home_dir().filter(|path| path.is_absolute());
    let opencode = home_path("OPENCODE_CONFIG_DIR").or_else(|| {
        home_path("XDG_CONFIG_HOME")
            .or_else(|| home.as_ref().map(|home| home.join(".config")))
            .map(|path| path.join("opencode"))
    });
    let cache = home_path("XDG_CACHE_HOME")
        .or_else(|| home.as_ref().map(|home| home.join(".cache")))
        .map(|path| path.join("opencode"));
    let pi = home_path("PI_CODING_AGENT_DIR")
        .or_else(|| home.as_ref().map(|home| home.join(".pi/agent")));
    check_at(opencode.as_deref(), cache.as_deref(), pi.as_deref())
}

fn check_at(
    opencode: Option<&Path>,
    cache: Option<&Path>,
    pi: Option<&Path>,
) -> impl Iterator<Item = Finding> {
    [
        ("opencode", "OpenCode", opencode.is_some_and(|dir| old_opencode(dir, cache))),
        ("pi", "Pi", pi.is_some_and(old_pi)),
    ]
    .into_iter()
    .filter(|(_, _, old)| *old)
    .map(|(id, host, _)| {
        finding(
            &format!("aft.plugin.{id}.older_schema"),
            Severity::Warning,
            format!("AFT's plugin in {host} is older than CortexKit's AFT and can no longer edit files or run commands. Update it: npx @cortexkit/aft@latest doctor --fix"),
            Vec::new(),
            causes::make(causes::PLUGIN_NEEDS_UPDATE).with_value("plugin", cortexkit_causes::Value::thing(if id == "opencode" { OPENCODE } else { PI })),
        )
    })
}

fn read_jsonc(path: &Path) -> Option<Value> {
    let text = read_bounded_config(open_content_file(path).ok()?, SETTINGS_LIMIT).ok()?;
    serde_json::from_str(&strip_jsonc(text.trim_start_matches('\u{feff}'))).ok()
}

fn older_version(version: &str) -> bool {
    // Ranges and tags are not exact pins; look at the installed package instead.
    static VERSION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\Av?(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\z").expect("valid version pattern")
    });
    let Some(parts) = VERSION.captures(version) else {
        return false;
    };
    let [Ok(major), Ok(minor), Ok(patch)] = [1, 2, 3].map(|i| parts[i].parse::<u64>()) else {
        return false;
    };
    let core = [major, minor, patch];
    let minimum = FIRST_PLUGIN_VERSION_WITH_CURRENT_SCHEMA;
    core < minimum || (core == minimum && parts.get(4).is_some())
}

fn registry_entry<'a>(entry: &'a str, package: &str) -> Option<&'a str> {
    let suffix = entry.trim().strip_prefix(package)?;
    if suffix.is_empty() {
        return Some("");
    }
    let spec = suffix.strip_prefix('@')?;
    // A settings value supplies only a package spec, never a cache path.
    (!spec.is_empty() && !spec.contains(['/', '\\', ':', '\0'])).then_some(spec)
}

fn manifest(root: &Path, package: &str) -> Option<Value> {
    let manifest = read_jsonc(&root.join("node_modules").join(package).join("package.json"))?;
    (manifest["name"].as_str() == Some(package)).then_some(manifest)
}

fn manifest_is_old(manifest: &Value) -> bool {
    manifest["version"].as_str().is_some_and(older_version)
}

fn old_opencode(dir: &Path, cache: Option<&Path>) -> bool {
    let jsonc = dir.join("opencode.jsonc");
    let path = if jsonc.exists() {
        jsonc
    } else {
        dir.join("opencode.json")
    };
    let Some(settings) = read_jsonc(&path) else {
        return false;
    };
    let specs = ["plugin", "plugins"]
        .into_iter()
        .filter_map(|key| settings[key].as_array())
        .flatten()
        .filter_map(|entry| {
            entry
                .as_str()
                .or_else(|| entry["package"].as_str())
                .or_else(|| entry.get(0)?.as_str())
        })
        .filter_map(|entry| registry_entry(entry, OPENCODE));
    specs.clone().any(older_version)
        || cache.is_some_and(|cache| {
            specs
                .into_iter()
                .next()
                .is_some_and(|spec| old_opencode_install(cache, spec))
        })
}

fn old_opencode_install(cache: &Path, spec: &str) -> bool {
    let latest = format!("{OPENCODE}@latest");
    let entry = if spec.is_empty() {
        OPENCODE.to_owned()
    } else {
        format!("{OPENCODE}@{spec}")
    };
    let v2 = cache
        .join("npm")
        .join(if spec.is_empty() { &latest } else { &entry });
    let path = match latest_opencode_generation(&v2) {
        Ok(Some(path)) => path,
        Ok(None) => cache.join("packages").join(entry),
        Err(_) => return false,
    };
    manifest(&path, OPENCODE).is_some_and(|manifest| manifest_is_old(&manifest))
}

fn latest_opencode_generation(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let entries = match path.read_dir() {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut latest = None;
    for (index, entry) in entries.enumerate() {
        // If the cache is unusually large, don't mistake a partial walk for
        // the latest installation.
        if index == 1024 {
            return Err(std::io::Error::other("too many OpenCode cache entries"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let Some(number) = name
            .to_str()
            .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|name| name.parse::<u64>().ok())
        else {
            continue;
        };
        if latest.as_ref().is_none_or(|(current, _)| number > *current) {
            latest = Some((number, entry.path()));
        }
    }
    Ok(latest.map(|(_, path)| path))
}

fn old_pi(dir: &Path) -> bool {
    let settings = read_jsonc(&dir.join("settings.json"));
    if let Some(packages) = settings
        .as_ref()
        .and_then(|settings| settings["packages"].as_array())
    {
        return old_pi_entries(dir, packages, "source");
    }
    [
        "extensions.json",
        "extensions.jsonc",
        "config.json",
        "config.jsonc",
    ]
    .into_iter()
    .filter_map(|name| read_jsonc(&dir.join(name)))
    .find_map(|settings| {
        settings
            .get("extensions")
            .or_else(|| settings.get("plugins"))?
            .as_array()
            .map(|entries| old_pi_entries(dir, entries, "name"))
    })
    .unwrap_or(false)
}

fn old_pi_entries(dir: &Path, entries: &[Value], object_key: &str) -> bool {
    let mut specs = entries
        .iter()
        .filter_map(|entry| entry.as_str().or_else(|| entry[object_key].as_str()))
        .filter_map(|source| registry_entry(source.strip_prefix("npm:").unwrap_or(source), PI));
    specs.clone().any(older_version)
        || (specs.next().is_some()
            && ["npm", "", "extensions"]
                .into_iter()
                .find_map(|parent| manifest(&dir.join(parent), PI))
                .is_some_and(|manifest| manifest_is_old(&manifest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn update_plugin_release_floor_when_the_database_schema_changes() {
        assert_eq!(
            (
                aft_db::db::CURRENT_SCHEMA_VERSION,
                FIRST_PLUGIN_VERSION_WITH_CURRENT_SCHEMA
            ),
            (29, [0, 65, 0]),
            "update the first plugin release with the new database schema",
        );
    }

    #[test]
    fn warns_for_older_opencode_pins_and_pi_installs_without_failing_on_bad_settings() {
        let home = tempfile::tempdir().unwrap();
        let opencode = home.path().join("opencode");
        let pi = home.path().join("pi");
        let cache = home.path().join("cache");
        let config = opencode.join("opencode.jsonc");
        let settings = pi.join("settings.json");
        let check = || check_at(Some(&opencode), Some(&cache), Some(&pi)).collect::<Vec<_>>();

        write(
            &config,
            r#"{
            // This is an exact pin, not a version range.
            "plugins": [{"package": "@cortexkit/aft-opencode@0.64.0"}],
        }"#,
        );
        write(
            &settings,
            r#"{"packages":[{"source":"npm:@cortexkit/aft-pi"}]}"#,
        );
        let pi_manifest = pi.join("npm/node_modules/@cortexkit/aft-pi/package.json");
        write(
            &pi_manifest,
            r#"{"name":"@cortexkit/aft-pi","version":"0.59.0"}"#,
        );
        let findings = check();
        assert_eq!(findings.len(), 2);
        assert!(findings
            .iter()
            .all(|finding| finding.severity() == Severity::Warning));
        assert_eq!(findings[0].summary(), "AFT's plugin in OpenCode is older than CortexKit's AFT and can no longer edit files or run commands. Update it: npx @cortexkit/aft@latest doctor --fix");
        assert_eq!(findings[1].summary(), "AFT's plugin in Pi is older than CortexKit's AFT and can no longer edit files or run commands. Update it: npx @cortexkit/aft@latest doctor --fix");

        write(
            &config,
            r#"{"plugin":[["@cortexkit/aft-opencode@latest", {}]]}"#,
        );
        write(
            &settings,
            r#"{"packages":["npm:@cortexkit/aft-pi@0.65.0"]}"#,
        );
        write(
            &pi_manifest,
            r#"{"name":"@cortexkit/aft-pi","version":"0.65.0"}"#,
        );
        let old_install = cache.join("npm/@cortexkit/aft-opencode@latest/9/node_modules/@cortexkit/aft-opencode/package.json");
        write(
            &old_install,
            r#"{"name":"@cortexkit/aft-opencode","version":"0.64.0"}"#,
        );
        assert_eq!(check().len(), 1);
        let new_install = cache.join("npm/@cortexkit/aft-opencode@latest/10/node_modules/@cortexkit/aft-opencode/package.json");
        write(
            &new_install,
            r#"{"name":"@cortexkit/aft-opencode","version":"0.65.0"}"#,
        );
        assert!(
            check().is_empty(),
            "the older cache generation is no longer active"
        );

        write(&config, "not JSON");
        write(&settings, &" ".repeat(SETTINGS_LIMIT + 1));
        assert!(check().is_empty());
    }
}
