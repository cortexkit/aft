//! Sources for the current read-side templates and summaries.
use cortexkit_role_tool_display::RecordSchema;
use cortexkit_role_tool_provider::views::{
    Summary, SummaryCase, SummaryForm, SummaryWhat, SummaryWhen,
};
use serde_json::{json, Value};

use super::{latest::document, served::Template};
use crate::subc::rich_ui::records::registry;

pub(super) mod words;
const FAMILIES: [(&str, &str, &str); 9] = [
    ("read", "read-side/read", "file"),
    ("grep", "read-side/grep", "search"),
    ("search", "read-side/search", "search"),
    ("glob", "read-side/glob", "search"),
    ("outline", "read-side/outline", "file"),
    ("zoom", "read-side/zoom", "file"),
    ("bash_status", "read-side/bash_status", "terminal"),
    ("bash_watch", "read-side/bash_watch", "terminal"),
    ("bash_kill", "read-side/bash_kill", "terminal"),
];

pub(super) fn family(tool: &str) -> Option<&'static str> {
    FAMILIES
        .iter()
        .find(|(name, ..)| *name == tool)
        .map(|&(_, family, _)| family)
}

pub(super) fn families() -> impl Iterator<Item = (&'static str, Template, RecordSchema)> {
    FAMILIES.iter().map(|&(tool, family, icon)| {
        let mut template = Template::new(template(tool, icon));
        template.summary = Some(summary(tool));
        let schema = registry::schema(tool).expect("read-side record producer");
        (family, template, schema)
    })
}

fn template(tool: &str, icon: &str) -> Value {
    let declarations = declarations(tool);
    let document = |profile: &str, body: &str| {
        document(profile, &words::fill(&format!("{declarations}\n{body}")))
    };
    // Bash task rows have no second part.
    let subtitle = if tool.starts_with("bash_") {
        ""
    } else {
        " subtitle={second}"
    };
    let page = if tool == "read" {
        include_str!("read_side/picture.page.ui").to_owned()
    } else {
        let (links, list, page_cap, page_declarations) = match tool {
            "grep" => (include_str!("read_side/grep.links.ui"), "files", 200, "export const more = (hits ?? 0) - (view.completion.shownHits ?? view.record.shownHits ?? 0) - (view.completion.offset ?? view.record.offset ?? 0)"),
            "search" => (include_str!("read_side/search.links.ui"), "files", 200, "export const more = (results ?? 0) - (view.completion.shownResults ?? view.record.shownResults ?? 0) - (view.completion.offset ?? view.record.offset ?? 0)"),
            "glob" => (include_str!("read_side/glob.links.ui"), "names", 500, "export const more = (names ?? 0) - (view.completion.shownNames ?? view.record.shownNames ?? 0)"),
            "outline" => (include_str!("read_side/outline.links.ui"), "targets", 0, "export const namedFile = !folder && (view.completion.targetCount ?? view.record.targetCount ?? 0) == 1"),
            "zoom" => (include_str!("read_side/symbol.links.ui"), "", 0, ""),
            _ => ("", "", 0, ""),
        };
        let links = links.replace("$LOCAL",
            "(view.detail.isRevision != true && !Contains(file.path, \"://\") && file.status != \"error\" && file.status != \"skipped\")");
        let (page_declarations, raw_output) = if list.is_empty() {
            (String::new(), "")
        } else {
            let extra_cut = match tool {
                "outline" => " || Count(Filter(Each(view.detail.targets ?? [], \"target\", {cuts: Count(Filter(Each(target.files ?? [], \"file\", {count: Count(file.symbols ?? [])}), \"count\", \">\", 500))}), \"cuts\", \">\", 0)) > 0".to_owned(),
                _ => format!(" || Count(view.detail.{list} ?? []) > {page_cap}"),
            };
            (format!("export const structured = (view.detail.root ?? view.record.root) != null && view.detail.{list} != null\n\nexport const detailCut = view.detail.truncated == true{extra_cut}\n\n{page_declarations}\n\n"), " && (!structured || view.detail.wholeOutput != true || detailCut)")
        };
        include_str!("read_side/page.ui")
            .replace("$PAGE_DECLARATIONS\n\n", &page_declarations)
            .replace("$RAW_OUTPUT_WHEN", raw_output)
            .replace(
                "$FILE_LINKS\n\n",
                if links.is_empty() {
                    ""
                } else {
                    "$FILE_LINKS\n\n"
                },
            )
            .replace("$FILE_LINKS", links.trim_end())
    };
    json!({
        "row": document(
            "tool_row",
            &include_str!("read_side/row.ui")
                .replace("$ICON", icon)
                .replace("$SUBTITLE", subtitle),
        ),
        "page": document("tool_page", &page.replace("$SUBTITLE", subtitle)),
    })
}

/// The shared failure words, then the tool's own `title`, `ended` and `warn`
/// declarations that the row and page bodies draw, plus `second` for all but
/// the bash task tools.
fn declarations(tool: &str) -> String {
    let own = match tool {
        "read" => include_str!("read_side/read.ui"),
        "grep" => include_str!("read_side/grep.ui"),
        "search" => include_str!("read_side/search.ui"),
        "glob" => include_str!("read_side/glob.ui"),
        "outline" => include_str!("read_side/outline.ui"),
        "zoom" => include_str!("read_side/zoom.ui"),
        "bash_status" => include_str!("read_side/bash_status.ui"),
        "bash_watch" => include_str!("read_side/bash_watch.ui"),
        "bash_kill" => include_str!("read_side/bash_kill.ui"),
        other => unreachable!("no read-side template for {other}"),
    };
    format!("{}\n{own}", include_str!("read_side/ended.ui"))
}

/// Words for the folded line ("Read 3 files") and the moving line
/// ("Reading display.rs…").
fn summary(tool: &str) -> Summary {
    let case = |verb: &str, now: &str| SummaryCase::new(words::text(verb), words::text(now));
    let mut case = match tool {
        "read" | "outline" | "zoom" => return read_summary(tool),
        "grep" | "search" | "glob" => {
            let mut case = case("searched", "searching");
            let what = if tool == "search" { "query" } else { "pattern" };
            case.what = Some(SummaryWhat::new(what, Some(SummaryForm::Text)));
            case.kind = Some("read".into());
            case
        }
        "bash_watch" | "bash_kill" | "bash_status" => {
            let (verb, now, kind) = match tool {
                "bash_watch" => ("waited_for", "waiting_for", "command"),
                "bash_kill" => ("stopped", "stopping", "command"),
                _ => ("checked_on", "checking_on", "housekeeping"),
            };
            let mut case = case(verb, now);
            case.kind = Some(kind.into());
            case
        }
        other => unreachable!("no read-side summary for {other}"),
    };
    if tool.starts_with("bash_") {
        case.one = Some(words::text("command"));
        case.many = Some(words::text("commands"));
        case.same = Some("taskId".into());
        case.what = Some(SummaryWhat::new("description", Some(SummaryForm::Text)));
    }
    if tool == "bash_kill" {
        let mut stopped = case.clone();
        // The record emits this result only for a killed task.
        stopped.when = Some(SummaryWhen::new("killResult", json!("stopped")));
        case.verb = words::text("tried_to_stop");
        return Summary::new(vec![stopped, case]);
    }
    Summary::new(vec![case])
}

fn read_summary(tool: &str) -> Summary {
    let named = |verb: &str, one: &str, many: &str| {
        let mut case = SummaryCase::new(words::text(verb), words::text("reading"));
        case.one = Some(words::text(one));
        case.many = Some(words::text(many));
        case.same = Some("path".into());
        case.what = Some(SummaryWhat::new("path", Some(SummaryForm::FileName)));
        case.kind = Some("read".into());
        case
    };
    let when = |mut case: SummaryCase, field: &str, is: Value| {
        case.when = Some(SummaryWhen::new(field, is));
        case
    };
    let mut cases = match tool {
        "read" => vec![
            when(
                named("listed", "folder", "folders"),
                "readKind",
                json!("folder"),
            ),
            when(
                named("read", "github_issue", "github_issues"),
                "readKind",
                json!("github_issue"),
            ),
            when(
                named("read", "github_pull_request", "github_pull_requests"),
                "readKind",
                json!("github_pull_request"),
            ),
        ],
        "outline" => vec![when(
            named("listed", "folder", "folders"),
            "folder",
            json!(true),
        )],
        "zoom" => Vec::new(),
        other => unreachable!("no read summary for {other}"),
    };
    // Failed or missing records have neither of these success-only fields.
    let (field, is) = if tool == "read" {
        ("readKind", json!(["text", "document", "picture", "binary"]))
    } else {
        ("coverage", json!(["complete", "incomplete"]))
    };
    cases.push(when(named("read", "file", "files"), field, is));
    cases.push(named("tried_to_read", "file", "files"));
    Summary::new(cases)
}

#[cfg(test)]
#[path = "read_side/tests.rs"]
mod tests;
