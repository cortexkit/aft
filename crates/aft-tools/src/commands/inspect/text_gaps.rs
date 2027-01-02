use super::*;

mod diagnostics;
pub(super) use diagnostics::language as diagnostic_language;

const GAP_HEADER: &str = "Not checked:";
const RETRY_MINUTE: &str = "Retry in about a minute.";

pub(super) fn before_gaps(text: &str, note: &str) -> String {
    match text.split_once("\n\nNot checked:\n") {
        Some((findings, gaps)) => format!("{findings}\n{note}\n\nNot checked:\n{gaps}"),
        None => format!("{text}\n{note}"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Rank {
    Diagnostics,
    MissingResult,
    Unsupported,
    Oversized,
    Unparsed,
    Informational,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(in crate::commands) struct Gap {
    rank: Rank,
    files: usize,
    headline: String,
    line: String,
}

impl Gap {
    fn new(rank: Rank, line: String) -> Self {
        Self {
            rank,
            files: 0,
            headline: line.clone(),
            line,
        }
    }

    pub(in crate::commands) fn missing_result(line: String) -> Self {
        Self::new(Rank::MissingResult, line)
    }

    pub(in crate::commands) fn diagnostics(line: String) -> Self {
        Self::new(Rank::Diagnostics, line)
    }

    pub(in crate::commands) fn off(category: &str) -> Self {
        Self::new(
            Rank::Informational,
            format!("{}: off for this project.", label(category)),
        )
    }
}

pub(in crate::commands) fn label(category: &str) -> &str {
    match category {
        "complexity" => "Complexity",
        "cycles" => "Import cycles",
        "dead_code" => "Dead code",
        "diagnostics" => "Diagnostics",
        "duplicates" => "Duplicates",
        "metrics" => "Metrics",
        "todos" => "TODOs",
        "unused_exports" => "Unused exports",
        other => other,
    }
}

pub(in crate::commands) fn joined(values: &[impl AsRef<str>], conjunction: &str) -> String {
    match values.split_last() {
        None => String::new(),
        Some((last, [])) => last.as_ref().to_string(),
        Some((last, rest)) => {
            let rest = rest
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{rest} {conjunction} {}", last.as_ref())
        }
    }
}

pub(super) fn scoped_skip_line(categories: &[&str]) -> String {
    format!(
        "{}: not checked for this scope{hint}.",
        joined(categories, "and"),
        hint =
            aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; run ", " without scope")
    )
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_scoped_inspect_advice() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let inspect = if bare { "inspect" } else { "aft_inspect" };
            assert_eq!(
                super::scoped_skip_line(&["Complexity"]),
                format!("Complexity: not checked for this scope; run {inspect} without scope."),
                "{catalog}"
            );
        });
    }
}

fn ranked(gaps: &[Gap]) -> Option<&Gap> {
    gaps.iter()
        .filter(|gap| gap.rank != Rank::Informational)
        .min_by(|a, b| gap_order(a, b))
}

fn gap_order(a: &Gap, b: &Gap) -> std::cmp::Ordering {
    (a.rank, std::cmp::Reverse(a.files), a.line.as_str()).cmp(&(
        b.rank,
        std::cmp::Reverse(b.files),
        b.line.as_str(),
    ))
}

fn status(gaps: &[Gap]) -> String {
    let Some(largest) = ranked(gaps) else {
        return "FRESH".to_string();
    };
    let remaining = gaps
        .iter()
        .filter(|gap| gap.rank != Rank::Informational)
        .count()
        - 1;
    let mut line = format!("PARTIAL: {}", largest.headline);
    match remaining {
        0 => {}
        1 => line.push_str(" 1 more gap at the end."),
        n => line.push_str(&format!(" {n} more gaps at the end.")),
    }
    line
}

pub(in crate::commands) fn render(mut findings: Vec<String>, mut gaps: Vec<Gap>) -> String {
    while findings.last().is_some_and(String::is_empty) {
        findings.pop();
    }
    if !findings.is_empty() {
        findings.insert(0, String::new());
    }
    findings.insert(0, status(&gaps));
    if !gaps.is_empty() {
        findings.push(String::new());
        findings.push(GAP_HEADER.into());
        gaps.sort_by(gap_order);
        findings.extend(gaps.into_iter().map(|gap| format!("- {}", gap.line)));
    }
    findings.join("\n")
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=119 => "a minute".into(),
        120..=3599 => format!("{} minutes", seconds / 60),
        3600..=7199 => "an hour".into(),
        7200..=86399 => format!("{} hours", seconds / 3600),
        86400..=172799 => "a day".into(),
        _ => format!("{} days", seconds / 86400),
    }
}

fn retry(estimate_ms: Option<u64>) -> String {
    estimate_ms.map_or_else(
        || RETRY_MINUTE.into(),
        |ms| format!("Retry in about {}.", duration(ms.div_ceil(1000).max(1))),
    )
}

fn is_building(value: &Value) -> bool {
    value["building"].is_object()
        || value["status"] == "pending"
        || value["code"] == "callgraph_building"
}

pub(super) fn older_result(value: &Value) -> Option<(String, &Value)> {
    if !is_building(value) {
        return None;
    }
    let cached = value.get("last_complete")?;
    let age = cached["age_s"].as_u64()?;
    let payload = cached
        .get("payload")
        .filter(|payload| payload.is_object())?;
    Some((duration(age), payload))
}

fn file_count(count: usize) -> String {
    format!("{count} {}", if count == 1 { "file" } else { "files" })
}

fn rows<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn not_counted() -> Gap {
    Gap::missing_result("Scope: not all files were counted. Retry.".into())
}

fn current_files(label: &str) -> Gap {
    Gap::new(
        Rank::Diagnostics,
        format!("{label}: couldn't confirm the files are current. Retry."),
    )
}

fn root_gap(gap: &Value) -> Gap {
    match gap["kind"].as_str() {
        Some("stat_verification_incomplete") => current_files("Files"),
        Some("watcher_pending") => Gap::missing_result(
            "Files: recent file changes aren't applied yet, so results may miss them. Retry."
                .into(),
        ),
        Some("watcher_unavailable") => {
            Gap::missing_result(crate::response_finalize::WATCHER_UNAVAILABLE_NOTICE.into())
        }
        Some("scope_inventory_pending") => not_counted(),
        Some("view_pending") => Gap::missing_result("Dead code: still building. Retry.".into()),
        _ if gap["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("scope_walk_truncated:")) =>
        {
            not_counted()
        }
        _ => Gap::missing_result("Analysis: didn't finish this time. Retry.".into()),
    }
}

pub(super) fn update_status(payload: &mut Map<String, Value>, sections: &Sections) {
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return;
    };
    let mut gaps = payload
        .get("summary")
        .and_then(Value::as_object)
        .map_or_else(Vec::new, |summary| collect(summary, sections));
    let mut new_lines = Vec::new();
    for gap in payload
        .get("gaps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if gap.get("categories").is_some() {
            continue;
        }
        let gap = root_gap(gap);
        if !gaps.iter().any(|existing| existing.line == gap.line) {
            let line = format!("- {}", gap.line);
            if !text.lines().any(|existing| existing == line) {
                new_lines.push(line);
            }
            gaps.push(gap);
        }
    }
    if gaps.iter().all(|gap| gap.rank == Rank::Informational) && payload["complete"] == false {
        let gap = Gap::missing_result("Analysis: didn't finish this time. Retry.".into());
        new_lines.push(format!("- {}", gap.line));
        gaps.push(gap);
    }
    let mut out = status(&gaps);
    if let Some((_, body)) = text.split_once('\n') {
        out.push('\n');
        let body = body
            .strip_suffix(crate::response_finalize::WATCHER_PENDING_NOTICE)
            .or_else(|| body.strip_suffix(crate::response_finalize::WATCHER_UNAVAILABLE_NOTICE))
            .map_or(body, str::trim_end);
        out.push_str(body);
    }
    if !new_lines.is_empty() {
        if !out.lines().any(|line| line == GAP_HEADER) {
            out.push_str("\n\nNot checked:");
        }
        out.push('\n');
        out.push_str(&new_lines.join("\n"));
    }
    payload.insert("text".into(), Value::String(out));
}

pub(super) fn collect(summary: &Map<String, Value>, sections: &Sections) -> Vec<Gap> {
    let mut gaps = Vec::new();
    let mut oversized = BTreeMap::<u8, Oversized>::new();
    let mut scoped_skips = Vec::new();
    let mut scoped_skip_rank = Rank::Informational;
    for (name, value) in summary {
        let category = label(name);
        if value["off"] == true {
            gaps.push(Gap::off(name));
            continue;
        }
        if value["not_computed"] == true {
            if !sections.detail_categories.is_empty()
                && !name
                    .parse()
                    .is_ok_and(|category| sections.includes(category))
            {
                continue;
            }
            scoped_skips.push(category);
            if category_is_incomplete(value) {
                scoped_skip_rank = Rank::MissingResult;
            }
            if !is_building(value) {
                continue;
            }
        } else if !category_is_incomplete(value) {
            continue;
        }
        if name == "diagnostics" {
            if let Some(display) = value
                .pointer("/gap_summary/display")
                .and_then(|value| serde_json::from_value::<Vec<Gap>>(value.clone()).ok())
            {
                gaps.extend(display);
            } else {
                diagnostics::collect(value, &mut gaps);
            }
            continue;
        }
        if is_building(value) || rows(value, "gaps").any(|gap| gap["kind"] == "view_pending") {
            let retry = retry(
                value
                    .pointer("/building/estimated_remaining_ms")
                    .and_then(Value::as_u64),
            );
            let line = older_result(value).map_or_else(
                || format!("{category}: still building. {retry}"),
                |(age, _)| {
                    format!("{category}: result from {age} ago; a new one is building. {retry}")
                },
            );
            let rank = if value["not_computed"] == true {
                Rank::Informational
            } else {
                Rank::MissingResult
            };
            gaps.push(Gap::new(rank, line));
            if value["not_computed"] == true {
                continue;
            }
        }
        let parsed = file_gap(
            value,
            "parse_errors",
            category,
            "parsed",
            sections,
            Rank::Unparsed,
            &mut gaps,
        );
        let mut unreadable = Vec::new();
        let mut skipped_for_size = false;
        for row in rows(value, "skipped_files") {
            let limit = match row["reason"].as_str() {
                Some(crate::inspect::scanners::source_text::TOO_LARGE) => 1,
                Some("over the 4 MiB size limit") => 4,
                _ => {
                    unreadable.push(row);
                    continue;
                }
            };
            skipped_for_size = true;
            let over = oversized.entry(limit).or_default();
            over.categories.insert(category);
            if let Some(path) = row["file"].as_str() {
                over.paths.insert(path);
            }
        }
        let total = value["skipped_files_count"].as_u64().unwrap_or_default() as usize;
        let omitted = total.saturating_sub(rows(value, "skipped_files").count());
        // The omitted files may have different reasons than the named ones.
        if omitted > 0 {
            gaps.push(Gap::new(
                Rank::Unparsed,
                format!("{category}: {} skipped.", file_count(omitted)),
            ));
        }
        let skipped = !unreadable.is_empty() || skipped_for_size || omitted > 0;
        if !unreadable.is_empty() {
            push_file_gap(
                unreadable,
                category,
                "read",
                sections,
                Rank::Unparsed,
                &mut gaps,
            );
        }
        let unsupported = unsupported_languages(value, category, &mut gaps);
        let mut other = false;
        for gap in rows(value, "gaps") {
            if matches!(
                gap["kind"].as_str(),
                Some("language_unsupported" | "view_pending")
            ) {
                continue;
            }
            let reason = gap["reason"].as_str().unwrap_or_default();
            if reason.starts_with("repositories in this folder not indexed yet") {
                gaps.push(Gap::missing_result(format!(
                    "{category}: no result for some repositories."
                )));
                other = true;
            } else if !is_building(value)
                && (reason.contains("wait budget")
                    || reason.contains("inspect_phase_timeout")
                    || reason.contains("inspect_request_timeout"))
            {
                gaps.push(Gap::missing_result(format!(
                    "{category}: didn't finish this time. Retry."
                )));
                other = true;
            }
        }
        if !other
            && !is_building(value)
            && !parsed
            && !skipped
            && !unsupported
            && !rows(value, "gaps").any(|gap| gap["kind"] == "view_pending")
        {
            let dubious_ownership = value["reason"].as_str().is_some_and(|reason| {
                crate::feature_status::is_git_identity_unavailable(reason)
                    && reason.contains("dubious ownership")
            });
            let suffix = if dubious_ownership {
                " (Git can't read the repository: dubious ownership)"
            } else {
                ""
            };
            gaps.push(Gap::missing_result(format!(
                "{category}: no result for this project{suffix}."
            )));
        }
    }
    if !scoped_skips.is_empty() {
        gaps.push(Gap::new(scoped_skip_rank, scoped_skip_line(&scoped_skips)));
    }
    gaps.extend(oversized.into_iter().map(|(limit, over)| over.gap(limit)));
    gaps
}

pub(super) fn diagnostic_gap_summary(payload: &Value) -> Vec<Gap> {
    let mut gaps = Vec::new();
    diagnostics::collect(payload, &mut gaps);
    gaps
}

#[derive(Default)]
struct Oversized<'a> {
    categories: BTreeSet<&'a str>,
    paths: BTreeSet<&'a str>,
}

impl Oversized<'_> {
    fn gap(self, limit: u8) -> Gap {
        let categories = joined(
            &self
                .categories
                .into_iter()
                .map(str::to_lowercase)
                .collect::<Vec<_>>(),
            "and",
        );
        let total = self.paths.len();
        let mut paths = self.paths.into_iter();
        let mut preview = [paths.next(), paths.next()]
            .into_iter()
            .flatten()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let omitted = total.saturating_sub(preview.len());
        if omitted > 0 {
            preview.push(format!("{omitted} more"));
        }
        Gap {
            rank: Rank::Oversized,
            files: total,
            headline: format!("Over {limit} MiB, skipped by {categories}."),
            line: format!(
                "Over {limit} MiB, skipped by {categories}: {}.",
                joined(&preview, "and")
            ),
        }
    }
}

fn unsupported_languages(value: &Value, category: &str, gaps: &mut Vec<Gap>) -> bool {
    let languages = rows(value, "gaps")
        .filter(|gap| gap["kind"] == "language_unsupported")
        .filter_map(|gap| Some((gap["language"].as_str()?, gap["files"].as_u64()? as usize)))
        .collect();
    push_unsupported_languages(languages, category, gaps, false)
}

fn push_unsupported_languages(
    mut languages: Vec<(&str, usize)>,
    category: &str,
    gaps: &mut Vec<Gap>,
    lower_bound: bool,
) -> bool {
    if languages.is_empty() {
        return false;
    }
    languages.sort_by_key(|&(language, files)| (std::cmp::Reverse(files), language));
    let files = languages.iter().map(|&(_, files)| files).sum();
    let (shown, omitted) = languages.split_at(languages.len().min(3));
    let mut preview = shown
        .iter()
        .enumerate()
        .map(|(index, (language, files))| {
            let count = if index == 0 {
                file_count(*files)
            } else {
                files.to_string()
            };
            let qualifier = if lower_bound { "at least " } else { "" };
            format!("{} ({qualifier}{count})", diagnostics::language(language))
        })
        .collect::<Vec<_>>();
    if !omitted.is_empty() {
        let languages = if omitted.len() == 1 {
            "language"
        } else {
            "languages"
        };
        preview.push(format!("{} more {languages}", omitted.len()));
    }
    let line = format!("{category}: no analysis for {}.", joined(&preview, "and"));
    gaps.push(Gap {
        rank: Rank::Unsupported,
        files,
        headline: line.clone(),
        line,
    });
    true
}

fn file_gap(
    value: &Value,
    key: &str,
    category: &str,
    verb: &str,
    sections: &Sections,
    rank: Rank,
    gaps: &mut Vec<Gap>,
) -> bool {
    let files = rows(value, key).collect::<Vec<_>>();
    if files.is_empty() {
        return false;
    }
    push_file_gap(files, category, verb, sections, rank, gaps);
    true
}

fn push_file_gap(
    files: Vec<&Value>,
    category: &str,
    verb: &str,
    sections: &Sections,
    rank: Rank,
    gaps: &mut Vec<Gap>,
) {
    let count = files.len();
    let headline = format!("{category}: {} couldn't be {verb}.", file_count(count));
    let mut line = headline.clone();
    if !sections.detail_categories.is_empty() {
        let (shown, omitted) = files.split_at(count.min(MAX_PARSE_FAILURE_FILES));
        let mut paths = shown
            .iter()
            .filter_map(|file| file["file"].as_str())
            .map(str::to_string)
            .collect::<Vec<_>>();
        if !omitted.is_empty() {
            paths.push(format!("{} more", omitted.len()));
        }
        if !paths.is_empty() {
            line = format!(
                "{}: {}.",
                headline.trim_end_matches('.'),
                joined(&paths, "and")
            );
        }
    }
    gaps.push(Gap {
        rank,
        files: count,
        headline,
        line,
    });
}
