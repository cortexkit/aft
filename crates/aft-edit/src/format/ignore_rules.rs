//! Ignore rules a formatter applies to a file it is given by name, but not to
//! text on stdin. AFT applies them itself, so an ignored file stays ignored.

use aft_base::network_share::look;
use std::path::Path;

/// Whether the project's settings tell `tool` to leave `path` alone.
/// Unreadable settings exclude nothing; the formatter reports them itself.
pub(super) fn excluded_before_run(tool: &str, path: &Path, working_dir: Option<&Path>) -> bool {
    match tool {
        // Biome refuses a named file in node_modules but formats it from stdin.
        "biome" => path
            .components()
            .any(|component| component.as_os_str() == "node_modules"),
        "oxfmt" => oxfmt_ignores(path, working_dir),
        "deno" => deno_excludes(path),
        _ => false,
    }
}

/// oxfmt before 0.50 formats ignored files from stdin.
fn oxfmt_ignores(path: &Path, working_dir: Option<&Path>) -> bool {
    let listed = working_dir.is_some_and(|dir| {
        look::read_to_string(dir.join(".prettierignore"))
            .is_ok_and(|rules| matches(dir, path, rules.lines().map(str::to_string)))
    });
    listed
        || path
            .ancestors()
            .skip(1)
            .find_map(|dir| Some((dir, read_jsonc(dir, &[".oxfmtrc.json", ".oxfmtrc.jsonc"])?)))
            .is_some_and(|(dir, config)| {
                matches(dir, path, strings(&config["ignorePatterns"]).into_iter())
            })
}

/// Deno uses the nearest configuration, plus that of the workspace around it.
fn deno_excludes(path: &Path) -> bool {
    let mut nearest = true;
    for dir in path.ancestors().skip(1) {
        let Some(config) = read_jsonc(dir, &["deno.json", "deno.jsonc"]) else {
            continue;
        };
        let workspace = config.get("workspace").is_some();
        if nearest || workspace {
            let mut patterns = strings(&config["exclude"]);
            patterns.extend(strings(&config["fmt"]["exclude"]));
            // Deno resolves every pattern from the configuration's folder,
            // which a leading slash means in gitignore syntax.
            let anchored = patterns.iter().map(|pattern| {
                let (negated, pattern) = match pattern.strip_prefix('!') {
                    Some(rest) => ("!", rest),
                    None => ("", pattern.as_str()),
                };
                let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
                format!("{negated}/{}", pattern.trim_start_matches('/'))
            });
            if matches(dir, path, anchored) {
                return true;
            }
        }
        if workspace {
            return false;
        }
        nearest = false;
    }
    false
}

/// Whether the rustfmt configuration for `path` lists it under `ignore`.
pub(super) fn rustfmt_ignores(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .find_map(|dir| {
            let source = [".rustfmt.toml", "rustfmt.toml"]
                .iter()
                .find_map(|name| look::read_to_string(dir.join(name)).ok())?;
            Some((dir, source))
        })
        .is_some_and(|(dir, source)| {
            let Ok(config) = toml::from_str::<toml::Value>(&source) else {
                return false;
            };
            let patterns = config
                .get("ignore")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
                .map(str::to_string);
            matches(dir, path, patterns)
        })
}

/// Match gitignore-style `patterns`, written relative to `dir`, against `path`.
fn matches(dir: &Path, path: &Path, patterns: impl Iterator<Item = String>) -> bool {
    let Ok(relative) = path.strip_prefix(dir) else {
        return false;
    };
    let mut rules = ignore::gitignore::GitignoreBuilder::new(dir);
    for pattern in patterns {
        // An invalid pattern matches nothing.
        let _ = rules.add_line(None, &pattern);
    }
    rules.build().is_ok_and(|rules| {
        rules
            .matched_path_or_any_parents(relative, false)
            .is_ignore()
    })
}

fn read_jsonc(dir: &Path, names: &[&str]) -> Option<serde_json::Value> {
    let source = names
        .iter()
        .find_map(|name| look::read_to_string(dir.join(name)).ok())?;
    // A file that doesn't parse still ends the search for the nearest one.
    Some(serde_json::from_str(&aft_base::jsonc::strip_jsonc(&source)).unwrap_or_default())
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .collect()
}
