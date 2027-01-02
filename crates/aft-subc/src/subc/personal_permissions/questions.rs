use super::*;

#[derive(Default)]
struct FilePatterns {
    resources: Vec<String>,
    shown: Vec<String>,
    has_alias: bool,
}

impl FilePatterns {
    fn add(
        &mut self,
        root: &Path,
        canonical_root: &Path,
        written: Option<&Path>,
        path: &Path,
        keep_named_inside: bool,
    ) {
        use aft_base::read_rules::{cwd_relative_permission_path, same_permission_path};

        let resolved = permission_path(root, canonical_root, path);
        let (first, second) = if Path::new(&resolved).is_absolute() {
            if let Some(written) = written {
                (
                    permission_path(root, canonical_root, written),
                    Some(resolved),
                )
            } else {
                (resolved, cwd_relative_permission_path(canonical_root, path))
            }
        } else if let Some(written) = written.filter(|_| keep_named_inside) {
            (permission_path(root, canonical_root, written), None)
        } else {
            (resolved, None)
        };
        if !self.shown.contains(&first) {
            self.shown.push(first.clone());
        }
        if !self
            .resources
            .iter()
            .any(|known| same_permission_path(known, &first))
        {
            self.resources.push(first.clone());
        }
        if let Some(second) = second.filter(|second| !same_permission_path(&first, second)) {
            self.has_alias = true;
            if !self
                .resources
                .iter()
                .any(|known| same_permission_path(known, &second))
            {
                self.resources.push(second);
            }
        }
    }

    fn apply(self, question: &mut Question) {
        if self.has_alias {
            question.always = question.patterns.clone();
            question.message = format!("Allow edit of {}?", self.shown.join(", "));
            if question.metadata["filepath"].is_string() {
                question.metadata["filepath"] = json!(self.shown[0]);
            }
        }
    }
}

/// Questions based on the call's arguments, rather than a diff or a grant
/// discovered during execution. Search tools check the query before a path rule.
pub(super) fn from_arguments(
    tool: &str,
    args: &Value,
    request: &RawRequest,
    root: &Path,
    canonical_root: &Path,
    named_targets: &[(&Path, PathBuf)],
) -> Option<Question> {
    let params = &request.params;
    let file_patterns = |paths: &[&str]| {
        let mut patterns = Vec::new();
        for path in paths {
            let pattern = permission_path(root, canonical_root, Path::new(path));
            if !patterns.contains(&pattern) {
                patterns.push(pattern);
            }
        }
        patterns
    };
    let mut files = FilePatterns::default();
    for (written, resolved) in named_targets {
        files.add(root, canonical_root, Some(written), resolved, true);
    }
    let edit_patterns = || {
        if files.resources.is_empty() {
            file_patterns(&named_paths(request))
        } else {
            files.resources.clone()
        }
    };
    let (permission, mut patterns, metadata) = match tool {
        "grep" | "glob" | "search" => {
            let pattern = if tool == "search" {
                args["query"]
                    .as_str()
                    .filter(|query| !query.trim().is_empty())
                    .or_else(|| args["pattern"].as_str())?
            } else {
                args["pattern"].as_str()?
            };
            let permission = if tool == "search" {
                "aft_search"
            } else {
                tool_label(tool)
            };
            let mut metadata = json!({"pattern": pattern});
            if tool != "search" {
                if let Some(path) = params["path"].as_str() {
                    metadata["path"] = json!(Path::new(path).components().collect::<PathBuf>());
                } else if params["path"].is_array() {
                    let paths = strings(params, "path")
                        .enumerate()
                        .map(
                            |(index, path)| match params["path_patterns"][index].as_str() {
                                Some(pattern) => Path::new(path).join(pattern),
                                None => PathBuf::from(path),
                            },
                        )
                        .map(|path| {
                            path.components()
                                .collect::<PathBuf>()
                                .to_string_lossy()
                                .into_owned()
                        })
                        .collect::<Vec<_>>();
                    metadata["path"] = json!(paths.join(" "));
                }
            }
            if tool == "grep" {
                if let Some(include) = args.get("include") {
                    metadata["include"] = include.clone();
                }
            }
            (permission, vec![pattern.to_owned()], metadata)
        }
        "delete" => {
            let paths = named_paths(request);
            (
                "edit",
                edit_patterns(),
                json!({"action":"delete", "count":paths.len()}),
            )
        }
        "move" => ("edit", edit_patterns(), json!({"action":"move"})),
        "ast_replace" if params["dry_run"] != true => {
            let paths = named_paths(request);
            let mut patterns = file_patterns(&paths);
            let globs = strings(params, "globs")
                .filter(|glob| !glob.starts_with('!'))
                .collect::<Vec<_>>();
            let metadata = if patterns.len() == 1 && globs.is_empty() && args.get("paths").is_some()
            {
                json!({"filepath":paths.first()})
            } else {
                json!({})
            };
            if args.get("paths").is_none() {
                patterns.clear();
            }
            patterns.extend(globs.into_iter().map(str::to_owned));
            ("edit", patterns, metadata)
        }
        _ => return None,
    };
    if patterns.is_empty() {
        patterns.push(".".into());
    }
    let mut question = Question {
        permission,
        message: format!("Allow {permission} of {}?", patterns.join(", ")),
        patterns,
        always: vec!["*".into()],
        metadata,
        exception: false,
        title: None,
        rules_only: false,
        about: None,
    };
    files.apply(&mut question);
    Some(question)
}

fn tool_label(tool: &str) -> &'static str {
    match tool {
        "grep" => "grep",
        "glob" => "glob",
        _ => unreachable!("already limited to search tools"),
    }
}

fn strings<'a>(params: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    params[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

pub(super) fn named_paths(request: &RawRequest) -> Vec<&str> {
    let params = &request.params;
    match request.command.as_str() {
        "delete_file" => params["file"]
            .as_str()
            .into_iter()
            .chain(strings(params, "files"))
            .collect(),
        "move_file" => params["file"]
            .as_str()
            .into_iter()
            .chain(params["destination"].as_str())
            .collect(),
        "ast_replace" => strings(params, "paths").collect(),
        _ => Vec::new(),
    }
}

pub(super) fn read_rule_paths(request: &RawRequest) -> Vec<&str> {
    let params = &request.params;
    match request.command.as_str() {
        "call_tree" | "callers" | "trace_to" | "trace_to_symbol" | "impact" | "trace_data" => {
            params["file"]
                .as_str()
                .into_iter()
                .chain(params["toFile"].as_str())
                .collect()
        }
        "inspect" => params["scope"]
            .as_str()
            .into_iter()
            .chain(strings(params, "scope"))
            .collect(),
        "outline" if params["files"] != true => params["file"]
            .as_str()
            .into_iter()
            .chain(strings(params, "files"))
            .filter(|path| resource_read(path).is_none())
            .collect(),
        "zoom" => params["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|target| target["file"].as_str())
            .filter(|path| resource_read(path).is_none())
            .collect(),
        _ => Vec::new(),
    }
}

pub(super) fn search_paths(params: &Value) -> impl Iterator<Item = &str> {
    params["path"]
        .as_str()
        .into_iter()
        .chain(strings(params, "path"))
}

/// A shell's command rules cannot account for commands typed a piece at a
/// time into a terminal. Ask about the text on that terminal, never about a
/// guessed command. Named keys and other control-only input need no question.
pub(super) fn terminal_text(harness: &str, request: &RawRequest, args: &Value) -> Option<Question> {
    use std::sync::LazyLock;
    if !matches!(harness, "opencode" | "opencode2") {
        return None;
    }
    static HIDDEN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}]").expect("Unicode categories"));
    let task = request.params["task_id"]
        .as_str()
        .or_else(|| args["taskId"].as_str())?;
    let input = args.get("input")?;
    let mut has_text = false;
    let mut text = String::new();
    for item in input
        .as_array()
        .map_or_else(|| std::slice::from_ref(input), Vec::as_slice)
    {
        let chunk = if let Some(key) = item["key"].as_str() {
            format!("<{key}>")
        } else {
            let raw = item
                .as_str()
                .map_or_else(|| item.to_string(), str::to_owned);
            has_text |= raw.chars().any(|ch| !ch.is_control());
            raw
        };
        text.push_str(&HIDDEN.replace_all(&chunk, |caps: &regex::Captures<'_>| {
            let ch = caps[0].chars().next().expect("one Unicode match");
            if ch == '\n' {
                "\n".into()
            } else {
                format!("\\u{{{:04x}}}", ch as u32)
            }
        }));
    }
    has_text.then(|| Question {
        permission: "shell",
        patterns: vec![format!("bash_write {task} {text}")],
        always: task
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
            .then(|| format!("bash_write {task} *"))
            .into_iter()
            .collect(),
        metadata: json!({}),
        message: format!("Allow text for terminal {task}: {text}"),
        exception: false,
        title: None,
        rules_only: false,
        about: Some(TERMINAL_TEXT),
    })
}

pub(super) fn change(root: &Path, patterns: Vec<String>, metadata: Value) -> Question {
    let patterns = if patterns.is_empty() {
        vec![permission_path(root, root, root)]
    } else {
        patterns
    };
    Question {
        permission: "edit",
        message: format!("Allow edit of {}?", patterns.join(", ")),
        patterns,
        always: vec!["*".into()],
        metadata,
        exception: false,
        title: None,
        rules_only: false,
        about: None,
    }
}

fn is_resource(path: &str) -> bool {
    path.starts_with("issue://") || path.starts_with("pr://")
}

pub(super) fn resource_read(resource: &str) -> Option<Question> {
    if !is_resource(resource)
        && !resource.starts_with("https://")
        && !resource.starts_with("http://")
    {
        return None;
    }
    Some(Question {
        permission: "read",
        patterns: vec![resource.into()],
        always: vec!["*".into()],
        metadata: json!({}),
        message: format!("Allow read of {resource}?"),
        exception: false,
        title: None,
        rules_only: false,
        about: None,
    })
}

pub(super) fn github(
    harness: &str,
    command: &str,
    params: &Value,
    response: &Value,
    subject: &Value,
) -> Option<Question> {
    let path = params["file"]
        .as_str()
        .filter(|path| is_resource(path))
        .or_else(|| strings(subject, "affected_paths").find(|path| is_resource(path)))?;
    let body = response["preview_diff"].as_str()?;
    let title = if command == "write" {
        "Publish GitHub comment?"
    } else {
        "Edit GitHub comment?"
    };
    let mut question = change(
        Path::new("."),
        vec![path.into()],
        json!({"filepath":path,"diff":body,"content":body}),
    );
    question.exception = true;
    question.title = Some(title);
    question.message = if harness == "pi" {
        body.into()
    } else {
        title.into()
    };
    Some(question)
}

/// OpenCode applies an additional permission rule before searching another checkout.
/// Inspect only entry metadata: running Git here could read repository config
/// or follow a gitfile before the person has allowed the outside read.
pub(super) fn external_search(grant: &AccessGrant, rules_only: bool) -> Question {
    let path = grant.path.as_path();
    let folder = if grant.kind == GrantKind::Subtree {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let root = folder
        .ancestors()
        .find(|ancestor| {
            std::fs::symlink_metadata(ancestor.join(".git"))
                .is_ok_and(|entry| entry.is_file() || entry.is_dir())
        })
        .unwrap_or(folder);
    let resource = root.join("*").to_string_lossy().into_owned();
    Question {
        permission: "aft_search_external",
        patterns: vec![resource.clone()],
        always: vec![resource],
        metadata: json!({"filepath":path,"root":root}),
        message: format!("Allow searching outside the project: {}", path.display()),
        exception: true,
        title: None,
        rules_only,
        about: None,
    }
}

pub(super) fn mutation(
    root: &Path,
    canonical_root: &Path,
    command: &str,
    params: &Value,
    response: &Value,
    diff: Option<&str>,
    baseline: &aft_tools::commands::edit_approval::Baseline,
) -> Option<Question> {
    let paths = baseline.paths();
    let fallback = || {
        paths
            .iter()
            .map(|path| permission_path(root, canonical_root, path))
            .collect()
    };
    if matches!(command, "undo" | "restore_checkpoint" | "safety_purge") {
        let mut patterns: Vec<String> = strings(response, "paths")
            .map(|path| permission_path(root, canonical_root, Path::new(path)))
            .collect();
        let mut metadata = match command {
            "undo" if params["file"].is_string() => json!({"filepath":params["file"]}),
            "undo" => json!({"operation":"undo", "paths":response["paths"]}),
            "restore_checkpoint" => json!({"checkpoint":params["name"]}),
            _ => {
                let path = Path::new(params["file"].as_str()?);
                let target = permission_path(root, canonical_root, path);
                let mut selected = vec![target.clone()];
                if path.is_dir() {
                    selected.push(Path::new(&target).join("*").to_string_lossy().into_owned());
                }
                for pattern in patterns {
                    if !selected.contains(&pattern) {
                        selected.push(pattern);
                    }
                }
                patterns = selected;
                json!({"filepath":path, "operation":"purge"})
            }
        };
        let history = command != "safety_purge";
        if let Some(diff) = diff.filter(|_| history) {
            if metadata["filepath"].is_null() {
                metadata["filepath"] = json!(patterns.first());
            }
            metadata["diff"] = json!(diff);
        }
        let mut question = change(root, patterns, metadata);
        if history && diff.is_none() {
            question.message.push_str(" The change can't be shown.");
        }
        return Some(question);
    }
    let mut files = FilePatterns::default();
    for target in baseline.named_paths() {
        files.add(
            root,
            canonical_root,
            Some(&target.written),
            &target.resolved,
            false,
        );
    }
    for path in paths.iter().filter(|path| {
        !baseline
            .named_paths()
            .iter()
            .any(|target| target.operation_path == **path)
    }) {
        files.add(root, canonical_root, None, path, false);
    }
    if command == "hashline_edit" {
        // Hashline's original absolute and relative patterns both remain in
        // force; a rule on either one may already close an in-project file.
        let mut patterns = if files.has_alias {
            files.resources.clone()
        } else {
            Vec::new()
        };
        for path in strings(response, "affected_paths")
            .chain(strings(response, "affected_rel_paths"))
            .chain(strings(response, "mv_destinations"))
        {
            if !patterns.iter().any(|pattern| pattern == path) {
                patterns.push(path.to_owned());
            }
        }
        let filepath = strings(response, "affected_rel_paths")
            .next()
            .or_else(|| patterns.first().map(String::as_str))?;
        let metadata = json!({"surface":"hashline", "filepath":filepath, "diff":diff?});
        let mut question = change(root, patterns, metadata);
        files.apply(&mut question);
        return Some(question);
    }
    let patterns: Vec<_> = strings(
        response,
        if command == "apply_patch" {
            "affected_paths"
        } else {
            "affected_rel_paths"
        },
    )
    .map(|path| permission_path(root, canonical_root, Path::new(path)))
    .collect();
    let patterns = if !files.resources.is_empty() {
        files.resources.clone()
    } else if patterns.is_empty() {
        fallback()
    } else {
        patterns
    };
    let filepath = response["filepath"]
        .as_str()
        .or_else(|| params["file"].as_str())?;
    let diff = diff?;
    let mut question = change(root, patterns, json!({"filepath":filepath, "diff":diff}));
    files.apply(&mut question);
    Some(question)
}
