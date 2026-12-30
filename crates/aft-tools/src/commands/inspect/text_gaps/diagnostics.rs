use super::*;
use crate::inspect::diagnostics_category::{
    EXCLUDED_BY_TSCONFIG_REASON_CODE, UNSUPPORTED_DIAGNOSTICS_REASON_CODE,
    XCODE_PROJECT_ONLY_REASON, XCODE_PROJECT_ONLY_REASON_CODE,
};

/// What to do about a file the checker crashed on, shown after the cause.
/// Retrying is not advised: the server repeats its crash record for the file.
const CHECKER_CRASH_ACTION: &str = "Run pyright on the file directly to check it.";

pub(in super::super) fn language(id: &str) -> String {
    match id {
        "rust" | "rust-analyzer" => "Rust",
        "json" => "JSON",
        "plaintext" => "Plain text",
        "typescript" | "typescript-native" => "TypeScript",
        "javascript" => "JavaScript",
        "biome" => "JavaScript/JSON lint",
        "oxlint" => "JavaScript lint",
        "pyright" | "ty" | "python" => "Python",
        "yaml" => "YAML",
        "clojure-lsp" => "Clojure",
        "elixir-ls" => "Elixir",
        "fsharp" => "F#",
        "haskell-language-server" => "Haskell",
        "jdtls" => "Java",
        "julials" => "Julia",
        "nixd" => "Nix",
        "ocaml-lsp" => "OCaml",
        "php-intelephense" => "PHP",
        "ruby-lsp" => "Ruby",
        "sourcekit-lsp" => "Swift",
        "csharp" => "C#",
        "clangd" => "C/C++",
        "lua-ls" => "Lua",
        "zls" => "Zig",
        "tinymist" => "Typst",
        "kotlin-ls" => "Kotlin",
        "slang-server" => "SystemVerilog",
        "texlab" => "LaTeX",
        "terraform-ls" => "Terraform",
        "" => "Diagnostics",
        other => {
            let mut chars = other.chars();
            return chars
                .next()
                .into_iter()
                .flat_map(char::to_uppercase)
                .chain(chars)
                .collect();
        }
    }
    .into()
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cause<'a> {
    Busy,
    Limit,
    Starting,
    Analyzing,
    Missing,
    NoAnswer,
    PersistentNoAnswer,
    /// The checker crashed on the file and keeps reporting that crash.
    CheckerCrashed,
    /// The checker crashed on the file again after AFT restarted it.
    CheckerCrashedAfterRestart,
    StaleLockfile,
    Worker,
    FindingLanguages,
    CurrentFiles,
    Scope,
    ScopeCap,
    Off,
    NoWorkspace(&'a str),
    XcodeProjectOnly,
    DidNotFinish,
    OutsideProject,
    ExcludedByTsconfig,
    /// The session's rights kept the checker from starting.
    Rights(&'static str),
}

fn classify<'a>(kind: &str, code: &str, producer: &str, reason: &'a str) -> Cause<'a> {
    let has = |needle| reason.contains(needle);
    let pyright = matches!(producer, "python" | "pyright" | "basedpyright");
    match (kind, code) {
        ("cargo_check_disabled_for_worker", _) | (_, "cargo_check_disabled_for_worker") => {
            return Cause::Worker
        }
        ("applicability_pending", _) => return Cause::FindingLanguages,
        ("uncovered_file", OUTSIDE_PROJECT_REASON_CODE) => return Cause::OutsideProject,
        ("uncovered_file", EXCLUDED_BY_TSCONFIG_REASON_CODE) => return Cause::ExcludedByTsconfig,
        ("uncovered_file", XCODE_PROJECT_ONLY_REASON_CODE) => return Cause::XcodeProjectOnly,
        _ => {}
    }
    if let Some(gap) = crate::lsp::server_start::rights_gap(reason) {
        return Cause::Rights(gap.text);
    }
    if code == "rust_analyzer_capacity_exhausted" || has("rust_analyzer_capacity_exhausted:") {
        Cause::Busy
    } else if reason.starts_with("checker_crashed_after_restart:") {
        Cause::CheckerCrashedAfterRestart
    } else if reason.starts_with("checker_crashed:") {
        Cause::CheckerCrashed
    } else if has("All language-server slots are busy") || has("language server limit reached") {
        Cause::Limit
    } else if has("scope_walk_truncated:") {
        Cause::Scope
    } else if reason.starts_with("not examined: a scoped inspect opens at most") {
        Cause::ScopeCap
    } else if has("inputs are still being verified")
        || has("could not be re-verified")
        || has("could not send it the current text")
        || has("no diagnostics for the current file content")
        || has("typescript_sync_document_changed:")
    {
        Cause::CurrentFiles
    } else if has("analysis_progress_pending:") || (pyright && has("still indexing")) {
        Cause::Analyzing
    } else if kind == "checking_producer"
        || has("still checking:")
        || has("cargo check still running")
        || (!pyright && has("producer has not settled"))
        || has("server startup is in progress")
        || has("still indexing")
    {
        Cause::Starting
    } else if let Some(marker) = reason
        .split_once("no workspace root marker found (looked for ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(markers, _)| markers.split(',').next().unwrap_or_default())
        .filter(|marker| !marker.is_empty())
    {
        Cause::NoWorkspace(marker)
    } else if has("cannot update the lock file") && has("--locked") {
        Cause::StaleLockfile
    } else if has("typescript_sync_unsupported:") {
        Cause::PersistentNoAnswer
    } else if has("Dockerfile diagnostics are unavailable.")
        || reason
            .split(';')
            .next()
            .is_some_and(|head| head.ends_with(" is unavailable"))
    {
        Cause::Missing
    } else if has("is disabled") || has("not enabled") || has("project closed") {
        Cause::Off
    } else if has("did not finish within its wait budget") {
        Cause::DidNotFinish
    } else {
        Cause::NoAnswer
    }
}

fn cargo_estimate_ms(reason: &str) -> Option<u64> {
    let (elapsed, last) = reason
        .split_once("cargo check running for ")?
        .1
        .split_once(" s; the last full check here took ")?;
    let elapsed = elapsed.parse::<u64>().ok()?;
    let last = last.split(';').next()?;
    let (minutes, seconds) = last.split_once(" m ").unwrap_or(("0", last));
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.strip_suffix(" s")?.parse::<u64>().ok()?;
    let total = minutes.saturating_mul(60).saturating_add(seconds);
    total
        .checked_sub(elapsed)
        .map(|seconds| seconds.saturating_mul(1000))
}

#[derive(Default)]
struct DiagnosticGapGroup<'a> {
    languages: BTreeMap<String, BTreeSet<&'a str>>,
    estimate_ms: Option<u64>,
}

pub(super) fn collect(value: &Value, out: &mut Vec<Gap>) {
    let mut groups = BTreeMap::<Cause<'_>, DiagnosticGapGroup<'_>>::new();
    let mut unsupported = BTreeMap::<&str, BTreeSet<&str>>::new();
    for gap in rows(value, "gaps") {
        let kind = gap["kind"].as_str().unwrap_or_default();
        if kind == "empty_scope" {
            out.push(Gap::diagnostics(
                "Diagnostics: no files in this scope.".into(),
            ));
            continue;
        }
        let source = if kind == "uncovered_file" {
            gap.get("cause").unwrap_or(gap)
        } else {
            gap
        };
        let reason = source["reason"]
            .as_str()
            .or_else(|| gap["reason"].as_str())
            .unwrap_or_default();
        let code = source["reason_code"].as_str().unwrap_or_default();
        if code == UNSUPPORTED_DIAGNOSTICS_REASON_CODE {
            unsupported
                .entry(source["language"].as_str().unwrap_or("unknown"))
                .or_default()
                .extend(gap["file"].as_str());
            continue;
        }
        let producer = source["producer"].as_str().unwrap_or_default();
        let cause = classify(kind, code, producer, reason);
        let starting = cause == Cause::Starting;
        let group = groups.entry(cause).or_default();
        if starting {
            group.estimate_ms = group.estimate_ms.max(cargo_estimate_ms(reason));
        }
        let files = group.languages.entry(language(producer)).or_default();
        files.extend(rows(gap, "affected_files").filter_map(Value::as_str));
        if kind == "uncovered_file" {
            files.extend(gap["file"].as_str());
        }
    }
    let has_unsupported = push_unsupported_languages(
        unsupported
            .into_iter()
            .map(|(language, files)| (language, files.len()))
            .collect(),
        "Diagnostics",
        out,
        rows(value, "gaps").any(|gap| {
            gap["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("scope_walk_truncated:"))
        }),
    );
    if groups.is_empty()
        && !has_unsupported
        && !rows(value, "gaps").any(|gap| gap["kind"] == "empty_scope")
    {
        groups
            .entry(Cause::NoAnswer)
            .or_default()
            .languages
            .entry(language(""))
            .or_default();
    }
    for (
        cause,
        DiagnosticGapGroup {
            languages,
            estimate_ms,
        },
    ) in groups
    {
        // A checker can be reported as starting without paths. A matching
        // per-file gap still contributes its path to the count.
        let files = languages
            .values()
            .flat_map(|paths| paths.iter().copied())
            .collect::<BTreeSet<_>>()
            .len();
        let only_language =
            (languages.len() == 1).then(|| languages.keys().next().unwrap().clone());
        let labels = languages.keys().cloned().collect::<Vec<_>>();
        let names = joined(&labels, "and");
        let label_text = |language: &str| {
            if language == "Diagnostics" || language.ends_with(" lint") {
                language.to_string()
            } else {
                format!("{language} errors")
            }
        };
        let prefix = if let Some(language) = &only_language {
            let label = label_text(language);
            if files == 0 {
                label
            } else {
                format!("{label}: {}", file_count(files))
            }
        } else {
            let parts = languages
                .into_iter()
                .map(|(lang, paths)| {
                    let label = label_text(&lang);
                    if paths.is_empty() {
                        label
                    } else {
                        format!("{label}: {}", file_count(paths.len()))
                    }
                })
                .collect::<Vec<_>>();
            joined(&parts, "and")
        };
        let (reason, action) = match cause {
            Cause::Busy => (
                format!(
                    "the {} checker was busy",
                    if labels.len() == 1 {
                        names.as_str()
                    } else {
                        "language"
                    }
                ),
                String::new(),
            ),
            Cause::Limit => ("too many language servers were busy".into(), String::new()),
            Cause::Starting => ("the checker is still starting".into(), retry(estimate_ms)),
            Cause::Analyzing => ("the checker is still analyzing".into(), RETRY_MINUTE.into()),
            Cause::Missing => {
                let reason = if labels.len() == 1 {
                    format!("no {names} language server is installed")
                } else {
                    "no language servers are installed for them".into()
                };
                (reason, String::new())
            }
            Cause::NoAnswer => ("the checker gave no answer".into(), RETRY_MINUTE.into()),
            Cause::PersistentNoAnswer => ("the checker gave no answer".into(), String::new()),
            // The server repeats a crash record until the file changes, so
            // retrying the same file cannot help.
            Cause::CheckerCrashed => ("the checker crashed".into(), CHECKER_CRASH_ACTION.into()),
            Cause::CheckerCrashedAfterRestart => (
                "the checker crashed, even after a restart".into(),
                CHECKER_CRASH_ACTION.into(),
            ),
            Cause::StaleLockfile => (
                "the checker couldn't load the project (Cargo.lock needs updating)".into(),
                String::new(),
            ),
            Cause::Off => ("the checker is off for this project".into(), String::new()),
            Cause::NoWorkspace(marker) => (
                format!("no project file (such as {marker}) was found for them"),
                String::new(),
            ),
            Cause::XcodeProjectOnly => (XCODE_PROJECT_ONLY_REASON.into(), String::new()),
            Cause::Rights(text) => (text.into(), String::new()),
            Cause::OutsideProject => (OUTSIDE_PROJECT_REASON.into(), String::new()),
            Cause::ExcludedByTsconfig => ("their tsconfig excludes them".into(), String::new()),
            other => {
                let mut gap = match other {
                    Cause::Worker => Gap::new(Rank::Diagnostics, "Rust compile errors aren't checked in worker sessions; run cargo check on a build server for them.".into()),
                    Cause::FindingLanguages => Gap::new(Rank::Diagnostics, format!("Diagnostics: still finding which languages to check. {RETRY_MINUTE}")),
                    Cause::CurrentFiles => current_files("Diagnostics"),
                    Cause::Scope => not_counted(),
                    Cause::ScopeCap => Gap::new(Rank::Diagnostics, format!("Diagnostics: {} not examined; narrow the scope.", file_count(files))),
                    Cause::DidNotFinish => Gap::new(Rank::Diagnostics, "Diagnostics: didn't finish this time. Retry.".into()),
                    _ => unreachable!(),
                };
                gap.files = files;
                out.push(gap);
                continue;
            }
        };
        let suffix = if action.is_empty() {
            String::new()
        } else {
            format!(" {action}")
        };
        let subject = if names == "Diagnostics" || cause == Cause::ExcludedByTsconfig {
            "Files"
        } else {
            names.as_str()
        };
        let verb = if only_language.is_some() && subject != "Files" {
            "wasn't"
        } else {
            "weren't"
        };
        let punctuation = if files == 0 { ":" } else { ";" };
        let headline_explanation = if cause == Cause::OutsideProject {
            let checker = if only_language.is_some() {
                "checker"
            } else {
                "checkers"
            };
            format!("; AFT runs the {names} {checker} only inside it")
        } else {
            String::new()
        };
        out.push(Gap {
            rank: Rank::Diagnostics,
            files,
            headline: format!(
                "{subject} {verb} checked for errors ({reason}{headline_explanation}).{suffix}"
            ),
            line: format!("{prefix}{punctuation} {reason}.{suffix}"),
        });
    }
}
