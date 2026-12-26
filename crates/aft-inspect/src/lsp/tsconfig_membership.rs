use aft_base::network_share::look;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::Value;

use crate::jsonc::strip_jsonc_with_whitespace;
use crate::lsp::roots::{find_workspace_root_with_mode, RootPathMode, ServerKey};

const TSCONFIG_JSON: &str = "tsconfig.json";
const CONFIG_MARKERS: [&str; 2] = [TSCONFIG_JSON, "jsconfig.json"];
pub(crate) const MAX_EXTENDS_DEPTH: usize = 16;
const TS_JS_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "d.ts", "js", "jsx", "mjs", "cjs", "mts", "cts", "d.mts", "d.cts",
];

/// Per-inspect-call cache for TypeScript project membership decisions.
///
/// `typescript-language-server` falls back to an inferred project when AFT opens
/// a TS/JS file that is excluded from the nearest tsconfig or jsconfig. That inferred project
/// does not inherit the build's `types`, `paths`, or other compiler options, so
/// diagnostics can diverge from `tsc -p`. This cache resolves the nearest
/// config within the server's workspace and lets callers suppress diagnostics
/// for files that the build would not check.
#[derive(Default)]
#[doc(hidden)]
pub struct TsconfigMembershipCache {
    projects: HashMap<PathBuf, Option<ResolvedTsConfig>>,
    canonical_paths: HashMap<PathBuf, PathBuf>,
    file_projects: HashMap<PathBuf, HashMap<PathBuf, Option<PathBuf>>>,
    clear_generation: u64,
}

impl TsconfigMembershipCache {
    #[doc(hidden)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all memoized project resolutions. Called when a tsconfig-like file
    /// changes (watcher) or on `configure`, so the next membership query
    /// re-reads from disk. A wholesale clear is intentional: nearest-tsconfig
    /// resolution and `extends` chains make per-key invalidation unsound (a new
    /// nested tsconfig or an edited `extends` parent changes membership for
    /// files keyed under a different directory).
    #[doc(hidden)]
    pub fn clear(&mut self) {
        self.projects.clear();
        self.canonical_paths.clear();
        self.file_projects.clear();
        self.clear_generation = self.clear_generation.wrapping_add(1);
    }

    #[doc(hidden)]
    pub fn generation(&self) -> u64 {
        self.clear_generation
    }

    /// Only TypeScript's diagnostics depend on membership in its project config.
    #[doc(hidden)]
    pub fn excludes_producer(&mut self, file: &Path, producer: &ServerKey) -> bool {
        producer.kind.is_typescript() && self.should_skip_diagnostics(file, &producer.root)
    }

    /// Return the config directory already resolved while selecting this file.
    pub(crate) fn checked_project_directory(&self, file: &Path, root: &Path) -> Option<&Path> {
        self.file_projects
            .get(self.canonical_paths.get(root)?)?
            .get(self.canonical_paths.get(file)?)?
            .as_deref()?
            .parent()
    }

    #[doc(hidden)]
    pub fn should_skip_diagnostics(&mut self, file: &Path, workspace_root: &Path) -> bool {
        if !is_ts_js_file(file) {
            return false;
        }

        let canonical_file = self
            .canonical_paths
            .entry(file.to_path_buf())
            .or_insert_with(|| canonical_or_normalized(file))
            .clone();
        let boundary = self
            .canonical_paths
            .entry(workspace_root.to_path_buf())
            .or_insert_with(|| canonical_or_normalized(workspace_root));
        let config_path = self
            .file_projects
            .entry(boundary.clone())
            .or_default()
            .entry(canonical_file.clone())
            .or_insert_with(|| {
                let dir = find_workspace_root_with_mode(
                    &canonical_file,
                    &CONFIG_MARKERS,
                    Some(boundary),
                    RootPathMode::WalkEntry,
                )?;
                // TypeScript prefers tsconfig.json over jsconfig.json in the same directory.
                CONFIG_MARKERS
                    .iter()
                    .map(|name| dir.join(name))
                    .find(|path| look::exists(&path))
            });
        let Some(config_path) = config_path else {
            return false;
        };

        let project = self
            .projects
            .entry(config_path.clone())
            .or_insert_with(|| load_project(config_path));

        match project {
            Some(project) => !project.contains_canonical(&canonical_file),
            None => false,
        }
    }
}

#[derive(Debug)]
struct ResolvedTsConfig {
    /// The explicitly listed members, sorted: generated projects list
    /// thousands, and every file with diagnostics is looked up.
    files: Vec<PathBuf>,
    include: PatternGroup,
    exclude: PatternGroup,
}

impl ResolvedTsConfig {
    fn contains_canonical(&self, file: &Path) -> bool {
        let listed = self.files.binary_search_by(|member| {
            #[cfg(test)]
            tests::MEMBER_COMPARISONS.with(|count| count.set(count.get() + 1));
            member.as_path().cmp(file)
        });
        if listed.is_ok() {
            return true;
        }

        self.include.is_match(file) && !self.exclude.is_match(file)
    }
}

#[derive(Debug)]
struct PatternGroup {
    groups: Vec<OriginGlobSet>,
}

impl PatternGroup {
    fn new(groups: Vec<OriginGlobSet>) -> Self {
        Self { groups }
    }

    fn is_match(&self, file: &Path) -> bool {
        self.groups.iter().any(|group| group.is_match(file))
    }
}

#[derive(Debug)]
struct OriginGlobSet {
    origin_dir: PathBuf,
    glob_set: GlobSet,
}

impl OriginGlobSet {
    fn is_match(&self, file: &Path) -> bool {
        let Ok(relative) = file.strip_prefix(&self.origin_dir) else {
            return false;
        };
        self.glob_set.is_match(relative)
    }
}

#[derive(Debug, Clone)]
struct Field<T> {
    origin_dir: PathBuf,
    value: T,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RawTsConfig {
    pub(crate) extends: Vec<String>,
    pub(crate) files: Option<Vec<String>>,
    pub(crate) include: Option<Vec<String>>,
    pub(crate) types: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    out_dir: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ResolvedFields {
    files: Option<Field<Vec<String>>>,
    include: Option<Field<Vec<String>>>,
    exclude: Option<Field<Vec<String>>>,
    out_dir: Option<Field<String>>,
}

fn load_project(config_path: &Path) -> Option<ResolvedTsConfig> {
    let mut visiting = HashSet::new();
    match resolve_tsconfig_fields(config_path, 0, &mut visiting) {
        Ok(fields) => build_resolved_config(config_path.parent()?, fields),
        Err(message) => {
            crate::slog_warn!(
                "[inspect:diagnostics] unable to resolve {}: {message}",
                config_path.display()
            );
            None
        }
    }
}

fn resolve_tsconfig_fields(
    tsconfig_path: &Path,
    depth: usize,
    visiting: &mut HashSet<PathBuf>,
) -> Result<ResolvedFields, String> {
    if depth > MAX_EXTENDS_DEPTH {
        return Err(format!(
            "tsconfig extends depth exceeded {MAX_EXTENDS_DEPTH} at {}",
            tsconfig_path.display()
        ));
    }

    let tsconfig_path = canonical_or_normalized(tsconfig_path);
    if !visiting.insert(tsconfig_path.clone()) {
        return Err(format!(
            "tsconfig extends cycle involving {}",
            tsconfig_path.display()
        ));
    }

    let raw = parse_tsconfig(&tsconfig_path)?;
    let origin_dir = tsconfig_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let mut resolved = ResolvedFields::default();
    for extends in &raw.extends {
        let parent = resolve_extends_path(&origin_dir, extends).ok_or_else(|| {
            format!(
                "unsupported or missing tsconfig extends '{extends}' from {}",
                tsconfig_path.display()
            )
        })?;
        let fields = resolve_tsconfig_fields(&parent, depth + 1, visiting)?;
        if fields.files.is_some() {
            resolved.files = fields.files;
        }
        if fields.include.is_some() {
            resolved.include = fields.include;
        }
        if fields.exclude.is_some() {
            resolved.exclude = fields.exclude;
        }
        if fields.out_dir.is_some() {
            resolved.out_dir = fields.out_dir;
        }
    }

    if let Some(files) = raw.files {
        resolved.files = Some(Field {
            origin_dir: origin_dir.clone(),
            value: files,
        });
    }
    if let Some(include) = raw.include {
        resolved.include = Some(Field {
            origin_dir: origin_dir.clone(),
            value: include,
        });
    }
    if let Some(exclude) = raw.exclude {
        resolved.exclude = Some(Field {
            origin_dir: origin_dir.clone(),
            value: exclude,
        });
    }
    if let Some(out_dir) = raw.out_dir {
        resolved.out_dir = Some(Field {
            origin_dir,
            value: out_dir,
        });
    }

    visiting.remove(&tsconfig_path);
    Ok(resolved)
}

fn parse_tsconfig(tsconfig_path: &Path) -> Result<RawTsConfig, String> {
    let source = look::read_to_string(tsconfig_path)
        .map_err(|err| format!("read {}: {err}", tsconfig_path.display()))?;
    parse_tsconfig_source(&source)
        .map_err(|err| format!("parse {}: {err}", tsconfig_path.display()))
}

pub(crate) fn parse_tsconfig_source(source: &str) -> serde_json::Result<RawTsConfig> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let value = serde_json::from_str::<Value>(&strip_jsonc_with_whitespace(source, ts_whitespace))?;
    Ok(RawTsConfig {
        extends: match value.get("extends") {
            Some(Value::String(single)) => vec![single.clone()],
            Some(Value::Array(array)) => array
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        },
        files: string_array_field(&value, "files"),
        include: string_array_field(&value, "include"),
        types: value
            .get("compilerOptions")
            .and_then(|options| string_array_field(options, "types")),
        exclude: string_array_field(&value, "exclude"),
        out_dir: value
            .get("compilerOptions")
            .and_then(|compiler_options| string_field(compiler_options, "outDir")),
    })
}

// Match tsserver's scanner outside strings, including its line-comment endings.
fn ts_whitespace(ch: char) -> char {
    match ch {
        '\r' | '\u{2028}' | '\u{2029}' => '\n',
        '\u{b}'
        | '\u{c}'
        | '\u{85}'
        | '\u{a0}'
        | '\u{1680}'
        | '\u{2000}'..='\u{200b}'
        | '\u{202f}'
        | '\u{205f}'
        | '\u{3000}'
        | '\u{feff}' => ' ',
        _ => ch,
    }
}

fn build_resolved_config(tsconfig_dir: &Path, fields: ResolvedFields) -> Option<ResolvedTsConfig> {
    let mut files = fields
        .files
        .as_ref()
        .map(|field| {
            field
                .value
                .iter()
                .filter_map(|file| aft_base::network_share::join_from_file(&field.origin_dir, file))
                .map(|file| canonical_or_normalized(&file))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    files.sort_unstable();
    files.dedup();

    let include = if let Some(field) = fields.include.as_ref() {
        PatternGroup::new(vec![compile_origin_globs(&field.origin_dir, &field.value)?])
    } else if fields.files.is_some() {
        // TypeScript semantics: when `files` is specified and `include` is
        // absent, ONLY the listed files are members — `include` does NOT default
        // to `**/*`. Defaulting it here made a files-only tsconfig match every
        // file, so build-excluded files leaked into the status-bar / aft_inspect
        // diagnostic counts. An empty include matches nothing; `files` membership
        // is still handled by the explicit list in ResolvedTsConfig::contains.
        PatternGroup::new(Vec::new())
    } else {
        PatternGroup::new(vec![compile_origin_globs(
            tsconfig_dir,
            &["**/*".to_string()],
        )?])
    };

    let exclude = if let Some(field) = fields.exclude.as_ref() {
        PatternGroup::new(vec![compile_origin_globs(&field.origin_dir, &field.value)?])
    } else {
        let mut defaults = vec![
            "node_modules".to_string(),
            "bower_components".to_string(),
            "jspm_packages".to_string(),
        ];
        let out_dir = fields.out_dir.as_ref().and_then(|out_dir| {
            aft_base::network_share::join_from_file(&out_dir.origin_dir, &out_dir.value)
        });
        if let Some(out_dir) = out_dir {
            defaults.push(path_relative_to(tsconfig_dir, &out_dir));
        }
        PatternGroup::new(vec![compile_origin_globs(tsconfig_dir, &defaults)?])
    };

    Some(ResolvedTsConfig {
        files,
        include,
        exclude,
    })
}

fn compile_origin_globs(origin_dir: &Path, patterns: &[String]) -> Option<OriginGlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let Some(pattern) = ts_pattern_to_glob(pattern) else {
            continue;
        };
        match glob(&pattern) {
            Ok(glob) => {
                builder.add(glob);
            }
            Err(err) => {
                crate::slog_warn!(
                    "[inspect:diagnostics] invalid tsconfig glob '{}' from {}: {err}",
                    pattern,
                    origin_dir.display()
                );
                continue;
            }
        }
    }

    let glob_set = match builder.build() {
        Ok(glob_set) => glob_set,
        Err(err) => {
            crate::slog_warn!(
                "[inspect:diagnostics] failed to build tsconfig glob set from {}: {err}",
                origin_dir.display()
            );
            return None;
        }
    };

    Some(OriginGlobSet {
        origin_dir: canonical_or_normalized(origin_dir),
        glob_set,
    })
}

fn glob(pattern: &str) -> Result<Glob, globset::Error> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
}

fn ts_pattern_to_glob(pattern: &str) -> Option<String> {
    let trimmed = pattern.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return None;
    }

    let trimmed = trimmed.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() {
        return Some("**/*".to_string());
    }

    if !has_wildcard(trimmed) && Path::new(trimmed).extension().is_none() {
        return Some(format!("{trimmed}/**/*"));
    }

    Some(trimmed.to_string())
}

fn resolve_extends_path(origin_dir: &Path, extends: &str) -> Option<PathBuf> {
    let raw = extends.trim();
    if raw.is_empty() {
        return None;
    }

    let raw_path = Path::new(raw);
    if raw_path.is_absolute()
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw == "."
        || raw == ".."
    {
        let base = aft_base::network_share::join_from_file(origin_dir, raw_path)?;
        return find_extends_candidate(&base);
    }

    // TypeScript resolves package extends with nodeNextJsonConfigResolver:
    // https://github.com/microsoft/TypeScript/blob/v5.9.3/src/compiler/commandLineParser.ts#L3612-L3644
    // Reject traversal before joining an untrusted specifier.
    let normalized = raw.replace('\\', "/");
    if normalized
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
        || normalized.starts_with('/')
    {
        return None;
    }
    let mut directory = origin_dir;
    loop {
        let node_modules = directory.join("node_modules");
        // A symlinked node_modules must not turn an ancestor lookup into a
        // read outside that ancestor's tree.
        if look::exists(&node_modules)
            && !canonical_or_normalized(&node_modules)
                .starts_with(canonical_or_normalized(directory))
        {
            directory = directory.parent()?;
            continue;
        }
        let base = node_modules.join(&normalized);
        if let Some(found) = find_package_extends_candidate(&base, &normalized, &node_modules) {
            return Some(found);
        }
        directory = directory.parent()?;
    }
}

fn find_extends_candidate(base: &Path) -> Option<PathBuf> {
    extends_candidates(base)
        .into_iter()
        .find(|candidate| look::is_file(&candidate))
        .map(|candidate| canonical_or_normalized(&candidate))
}

fn find_package_extends_candidate(
    base: &Path,
    specifier: &str,
    node_modules: &Path,
) -> Option<PathBuf> {
    // TypeScript checks package.json's `tsconfig` field before tsconfig.json:
    // https://github.com/microsoft/TypeScript/blob/v5.9.3/src/compiler/moduleNameResolver.ts#L2481-L2544
    // Scoped names have two segments; unscoped names have one.
    let parts: Vec<_> = specifier.split('/').collect();
    let package_parts = if parts.first()?.starts_with('@') {
        2
    } else {
        1
    };
    if parts.len() == package_parts {
        let package_dir = parts
            .iter()
            .take(package_parts)
            .fold(node_modules.to_path_buf(), |dir, part| dir.join(part));
        let package_json = package_dir.join("package.json");
        if canonical_or_normalized(&package_dir).starts_with(canonical_or_normalized(node_modules))
            && canonical_or_normalized(&package_json)
                .starts_with(canonical_or_normalized(node_modules))
        {
            if let Ok(source) = look::read_to_string(package_json) {
                if let Ok(value) = serde_json::from_str::<Value>(&source) {
                    if let Some(field) = string_field(&value, "tsconfig") {
                        let target = aft_base::network_share::join_from_file(&package_dir, field);
                        if let Some(found) =
                            target.and_then(|target| find_extends_candidate(&target))
                        {
                            if found.starts_with(canonical_or_normalized(node_modules)) {
                                return Some(found);
                            }
                        }
                    }
                }
            }
        }
    }
    find_extends_candidate(base)
        .filter(|found| found.starts_with(canonical_or_normalized(node_modules)))
}

pub(crate) fn extends_candidates(base: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    candidates.push(base.to_path_buf());

    if base.extension().and_then(|extension| extension.to_str()) != Some("json") {
        let mut with_json = base.as_os_str().to_os_string();
        with_json.push(".json");
        candidates.push(PathBuf::from(with_json));
    }

    if base.extension().is_none() {
        candidates.push(base.join(TSCONFIG_JSON));
    }

    candidates
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn string_array_field(value: &Value, key: &str) -> Option<Vec<String>> {
    let array = value.get(key)?.as_array()?;
    Some(
        array
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

pub(crate) fn has_wildcard(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

pub(crate) fn is_ts_js_file(path: &Path) -> bool {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    TS_JS_EXTENSIONS
        .iter()
        .any(|extension| filename.ends_with(&format!(".{extension}")))
}

fn path_relative_to(base: &Path, path: &Path) -> String {
    let normalized_base = canonical_or_normalized(base);
    let normalized_path = canonical_or_normalized(path);
    normalized_path
        .strip_prefix(&normalized_base)
        .unwrap_or(&normalized_path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
    // Both branches must agree on verbatim form: bare canonicalize returns
    // \?\-prefixed paths on Windows while the lexical fallback is clean, so
    // membership decisions flipped with filesystem luck. Route the canonical
    // branch through the same verbatim-stripping normalizer.
    crate::path_identity::canonicalize_normalized(path)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{TsconfigMembershipCache, Value};

    thread_local! {
        pub(super) static MEMBER_COMPARISONS: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    fn write(path: &std::path::Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn tsconfig_whitespace_is_normalized_only_outside_strings() {
        let config = super::parse_tsconfig_source(concat!(
            "{ // line comment\u{2028}",
            "\u{a0}\"files\":[\"with\u{a0}space.ts\",\u{200b}],",
            "// line comment\u{2029}\"compilerOptions\":{\"types\":[\"./runtime.d.ts\"]},}",
        ))
        .unwrap();
        assert_eq!(config.files.unwrap(), ["with\u{a0}space.ts"]);
        assert_eq!(config.types.unwrap(), ["./runtime.d.ts"]);
    }

    #[test]
    fn skips_file_excluded_by_nearest_tsconfig() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("tsconfig.json"),
            r#"{
              "include": ["src/**/*.ts"],
              "exclude": ["src/**/*.test.ts"],
            }"#,
        );
        let test_file = root.join("src/foo.test.ts");
        let src_file = root.join("src/foo.ts");
        write(&test_file, "test('x', () => {});\n");
        write(&src_file, "export const x = 1;\n");

        let mut cache = TsconfigMembershipCache::new();
        assert!(cache.should_skip_diagnostics(&test_file, root));
        assert!(!cache.should_skip_diagnostics(&src_file, root));
    }

    #[test]
    fn nearer_jsconfig_wins_but_tsconfig_wins_a_tie() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let package = root.join("workers/catalog");
        let file = package.join("test/registry.node.mjs");
        write(&file, "export const value = 1;\n");
        write(&root.join("tsconfig.json"), r#"{"include":["src"]}"#);
        write(
            &package.join("jsconfig.json"),
            r#"{"include":["**/*.mjs"]}"#,
        );
        let mut cache = TsconfigMembershipCache::new();
        assert!(!cache.should_skip_diagnostics(&file, root));

        write(&package.join("tsconfig.json"), r#"{"include":["src"]}"#);
        cache.clear();
        assert!(cache.should_skip_diagnostics(&file, root));
    }

    #[test]
    fn cached_membership_respects_each_server_workspace() {
        let dir = tempdir().unwrap();
        let parent = dir.path();
        let workspace = parent.join("side-checkout");
        let file = workspace.join("index.mjs");
        write(&file, "export const value = 1;\n");
        write(&parent.join("tsconfig.json"), r#"{"include":["src"]}"#);
        let mut cache = TsconfigMembershipCache::new();
        assert!(cache.should_skip_diagnostics(&file, parent));
        assert!(!cache.should_skip_diagnostics(&file, &workspace));
        assert!(cache.should_skip_diagnostics(&file, parent));
    }

    #[test]
    fn files_are_not_subject_to_exclude() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("tsconfig.json"),
            r#"{
              "files": ["src/foo.test.ts"],
              "exclude": ["src/**/*.test.ts"]
            }"#,
        );
        let test_file = root.join("src/foo.test.ts");
        write(&test_file, "export const x = 1;\n");

        let mut cache = TsconfigMembershipCache::new();
        assert!(!cache.should_skip_diagnostics(&test_file, root));
    }

    #[test]
    fn files_only_tsconfig_excludes_unlisted_files() {
        // `files` present + `include` absent → ONLY the listed files are members;
        // `include` must NOT default to **/*. An unlisted sibling should be
        // skipped (not counted in diagnostics).
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("tsconfig.json"),
            r#"{
              "files": ["src/entry.ts"]
            }"#,
        );
        let listed = root.join("src/entry.ts");
        let unlisted = root.join("src/other.ts");
        write(&listed, "export const a = 1;\n");
        write(&unlisted, "export const b = 2;\n");

        let mut cache = TsconfigMembershipCache::new();
        // Listed file is a member (not skipped).
        assert!(!cache.should_skip_diagnostics(&listed, root));
        // Unlisted file is NOT a member → skipped.
        assert!(cache.should_skip_diagnostics(&unlisted, root));
    }

    #[test]
    fn a_long_files_list_is_searched_not_walked() {
        const LISTED: usize = 1_000;
        let dir = tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let listed = (0..LISTED)
            .map(|index| root.join(format!("src/part{}/file{index}.ts", index % 7)))
            .collect::<Vec<_>>();
        for file in &listed {
            write(file, "");
        }
        let unlisted = root.join("src/part3/other.ts");
        let excluded = root.join("build/out.ts");
        write(&unlisted, "");
        write(&excluded, "");
        // Listed in an order that is not sorted, and one of them twice.
        let names = (0..LISTED)
            .rev()
            .chain([5])
            .map(|index| format!("src/part{}/file{index}.ts", index % 7))
            .collect::<Vec<_>>();
        let config = |rest: Value| {
            let mut config = serde_json::json!({"files": names});
            config
                .as_object_mut()
                .unwrap()
                .extend(rest.as_object().unwrap().clone());
            write(&root.join("tsconfig.json"), &config.to_string());
        };

        config(serde_json::json!({"exclude": ["src"]}));
        let mut cache = TsconfigMembershipCache::new();
        MEMBER_COMPARISONS.with(|count| count.set(0));
        for file in &listed {
            assert!(!cache.should_skip_diagnostics(file, &root));
        }
        assert!(cache.should_skip_diagnostics(&unlisted, &root));
        assert!(cache.should_skip_diagnostics(&excluded, &root));
        let comparisons = MEMBER_COMPARISONS.with(std::cell::Cell::get);
        // A walk of the list compares about LISTED * LISTED / 2 paths. Finding
        // a listed file takes at least one comparison, so fewer would mean that
        // the search in use counts none.
        assert!(
            (LISTED..=(LISTED + 2) * 12).contains(&comparisons),
            "{comparisons} path comparisons for {} files",
            LISTED + 2
        );

        // An unlisted file still depends on the patterns, and a changed
        // project is read again once the cache is cleared.
        config(serde_json::json!({"include": ["src"]}));
        cache.clear();
        assert!(!cache.should_skip_diagnostics(&listed[0], &root));
        assert!(!cache.should_skip_diagnostics(&unlisted, &root));
        assert!(cache.should_skip_diagnostics(&excluded, &root));
    }

    #[test]
    fn bare_package_extends_filters_outside_include() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("node_modules/@tsconfig/bun/tsconfig.json"),
            "{}\n",
        );
        write(
            &root.join("tsconfig.json"),
            r#"{"extends":"@tsconfig/bun/tsconfig.json","include":["src"]}"#,
        );
        let included = root.join("src/a.ts");
        let excluded = root.join("scripts/b.ts");
        write(&included, "export const a = 1;\n");
        write(&excluded, "export const b = 2;\n");
        let mut cache = TsconfigMembershipCache::new();
        assert!(!cache.should_skip_diagnostics(&included, root));
        assert!(cache.should_skip_diagnostics(&excluded, root));
    }

    #[test]
    fn bare_package_extends_searches_parent_node_modules() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(&root.join("node_modules/config/tsconfig.json"), "{}\n");
        write(
            &root.join("packages/pkg/tsconfig.json"),
            r#"{"extends":"config","include":["src"]}"#,
        );
        let excluded = root.join("packages/pkg/scripts/b.ts");
        write(&excluded, "export const b = 2;\n");
        assert!(TsconfigMembershipCache::new().should_skip_diagnostics(&excluded, root));
    }

    #[test]
    fn package_json_tsconfig_field_precedes_default() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("node_modules/config/package.json"),
            r#"{"tsconfig":"configs/base.json"}"#,
        );
        write(
            &root.join("node_modules/config/configs/base.json"),
            r#"{"files":["src/a.ts"]}"#,
        );
        write(
            &root.join("node_modules/config/tsconfig.json"),
            r#"{"include":["scripts"]}"#,
        );
        write(&root.join("tsconfig.json"), r#"{"extends":"config"}"#);
        let included = root.join("node_modules/config/configs/src/a.ts");
        let excluded = root.join("scripts/b.ts");
        write(&included, "export const a = 1;\n");
        write(&excluded, "export const b = 2;\n");
        let fields =
            super::resolve_tsconfig_fields(&root.join("tsconfig.json"), 0, &mut Default::default())
                .unwrap();
        let project = super::build_resolved_config(root, fields).unwrap();
        // The inherited files list is relative to its own config, not the child.
        assert!(project.contains_canonical(&super::canonical_or_normalized(&included)));
        assert!(!project.contains_canonical(&super::canonical_or_normalized(&excluded)));
    }

    #[test]
    fn array_extends_later_parent_overrides_earlier_fields() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("node_modules/first/tsconfig.json"),
            r#"{"files":["a.ts"]}"#,
        );
        write(
            &root.join("node_modules/second/tsconfig.json"),
            r#"{"files":["b.ts"]}"#,
        );
        write(
            &root.join("tsconfig.json"),
            r#"{"extends":["first","second"]}"#,
        );
        let a = root.join("node_modules/first/a.ts");
        let b = root.join("node_modules/second/b.ts");
        write(&a, "export const a = 1;\n");
        write(&b, "export const b = 2;\n");
        let fields =
            super::resolve_tsconfig_fields(&root.join("tsconfig.json"), 0, &mut Default::default())
                .unwrap();
        let project = super::build_resolved_config(root, fields).unwrap();
        assert!(!project.contains_canonical(&super::canonical_or_normalized(&a)));
        assert!(project.contains_canonical(&super::canonical_or_normalized(&b)));
    }

    #[test]
    fn missing_bare_package_retains_warning_and_fallback() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("tsconfig.json"),
            r#"{"extends":"not-installed","include":["src"]}"#,
        );
        let excluded = root.join("scripts/b.ts");
        write(&excluded, "export const b = 2;\n");
        let error =
            super::resolve_tsconfig_fields(&root.join("tsconfig.json"), 0, &mut Default::default())
                .unwrap_err();
        assert!(
            error.contains("unsupported or missing tsconfig extends 'not-installed'"),
            "{error}"
        );
        assert!(!TsconfigMembershipCache::new().should_skip_diagnostics(&excluded, root));
    }

    #[test]
    fn bare_package_windows_separators_and_traversal() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("node_modules/@tsconfig/bun/tsconfig.json"),
            "{}\n",
        );
        assert!(super::resolve_extends_path(root, "@tsconfig\\bun\\tsconfig.json").is_some());
        assert!(super::resolve_extends_path(root, "@tsconfig\\..\\outside").is_none());
    }

    #[test]
    fn malformed_tsconfig_falls_through() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(&root.join("tsconfig.json"), "{ not valid jsonc");
        let file = root.join("src/foo.test.ts");
        write(&file, "export const x = 1;\n");

        let mut cache = TsconfigMembershipCache::new();
        assert!(!cache.should_skip_diagnostics(&file, root));
    }
}
