//! Views for the read-side tools: read, grep, search, glob, outline, zoom and
//! the bash task tools. Serve the pins the current catalog offers, and keep
//! the exact definition for any older pin whose view has already shipped.
//! These views start at template revision 1.
use std::collections::BTreeMap;
use std::sync::LazyLock;

use cortexkit_role_tool_provider::{
    catalog::{CatalogTool, ToolVersion},
    views::{Summary, SummaryCase, SummaryForm, SummaryWhat, SummaryWhen, ViewManifest, ViewTool},
};
use serde_json::{json, Value};

use super::{current::CATALOG_DIGEST, versions};
use crate::subc::rich_ui::records::registry;

pub(super) mod words;

const TEMPLATE_REVISION: u64 = 1;
const OUTCOME_SUMMARY_REVISION: u64 = 2;
const PICTURE_PAGE_REVISION: u64 = 3;
const BASH_STATUS_V1_PIN: &str =
    "tp2:bash_status:d6a69ca626fb7e4e733a2e253e23deec542462ec598c417265f2846303c16f1c:1";

/// The tools that get these views, with the sign each row shows.
const TOOLS: [(&str, &str); 9] = [
    ("read", "file"),
    ("grep", "search"),
    ("search", "search"),
    ("glob", "search"),
    ("outline", "file"),
    ("zoom", "file"),
    ("bash_status", "terminal"),
    ("bash_watch", "terminal"),
    ("bash_kill", "terminal"),
];

static VIEWS: LazyLock<BTreeMap<String, Vec<ViewManifest>>> = LazyLock::new(|| {
    let mut views = BTreeMap::new();
    for tool in versions::current_pin_tools() {
        let Some((_, icon)) = TOOLS.iter().find(|(name, _)| *name == tool.name) else {
            continue;
        };
        let pin = tool.schema_pin().encode().expect("current read-side pin");
        views
            .entry(pin)
            .or_insert_with(|| vec![manifest(tool, icon)]);
    }
    let current = views
        .values()
        .filter_map(|history| history.last())
        .find(|view| {
            view.tool
                .as_ref()
                .is_some_and(|tool| tool.name == "bash_status")
        })
        .expect("current bash_status view");
    let schema = serde_json::from_str(include_str!("read_side/bash-status-v1-schema.json"))
        .expect("shipped bash_status 1.0 schema");
    let previous = current.clone().with_tool(ViewTool::new_versioned(
        "bash_status",
        schema,
        ToolVersion::new(1, 0, 0),
    ));
    assert!(previous
        .check_pin(BASH_STATUS_V1_PIN)
        .expect("shipped bash_status pin"));
    assert!(views
        .insert(BASH_STATUS_V1_PIN.into(), vec![previous])
        .is_none());

    // Keep the exact old read pages for callers that already pinned the templates.
    let kept: BTreeMap<String, ViewManifest> =
        serde_json::from_str(include_str!("read_side/kept_read_v2.json"))
            .expect("shipped read views");
    for (pin, previous) in kept {
        assert!(previous.check_pin(&pin).expect("shipped read pin"));
        views.entry(pin).or_default().insert(0, previous);
    }
    views
});

fn manifest(tool: &CatalogTool, icon: &str) -> ViewManifest {
    let schema = registry::schema(&tool.name).expect("read-side record producer");
    let declarations = declarations(&tool.name);
    let document = |profile: &str, body: &str| {
        json!({
            "schema": "occipital.template/1",
            "profile": profile,
            "executionDialect": "1.0",
            "catalog": {"version": "1.1", "digest": CATALOG_DIGEST},
            "reads": [],
            "source": words::fill(&format!("{declarations}\n{body}")),
        })
    };
    // Bash task rows have no second part.
    let subtitle = if tool.name.starts_with("bash_") {
        ""
    } else {
        " subtitle={second}"
    };
    let page = if tool.name == "read" {
        include_str!("read_side/picture.page.ui")
    } else {
        include_str!("read_side/page.ui")
    };
    let template = json!({
        "row": document(
            "tool_row",
            &include_str!("read_side/row.ui")
                .replace("$ICON", icon)
                .replace("$SUBTITLE", subtitle),
        ),
        "page": document("tool_page", &page.replace("$SUBTITLE", subtitle)),
    });
    // A view names the tool's major version only; minor and patch are
    // catalog metadata.
    let view_tool = match &tool.version {
        Some(version) => ViewTool::new_versioned(
            &tool.name,
            tool.input_schema.clone(),
            ToolVersion::new(version.major, 0, 0),
        ),
        None => ViewTool::new(&tool.name, tool.input_schema.clone(), tool.semantics),
    };
    let revision = match tool.name.as_str() {
        "read" => PICTURE_PAGE_REVISION,
        "outline" | "zoom" | "bash_kill" => OUTCOME_SUMMARY_REVISION,
        _ => TEMPLATE_REVISION,
    };
    ViewManifest::new(schema, Vec::new(), template)
        .with_template_revision(revision)
        .with_tool(view_tool)
        .with_summary(summary(&tool.name))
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
        ("readKind", json!(["text", "picture", "binary"]))
    } else {
        ("coverage", json!(["complete", "incomplete"]))
    };
    cases.push(when(named("read", "file", "files"), field, is));
    cases.push(named("tried_to_read", "file", "files"));
    Summary::new(cases)
}

pub(super) fn view(pin: &str) -> Option<&'static ViewManifest> {
    VIEWS.get(pin)?.last()
}

pub(super) fn pins() -> impl Iterator<Item = &'static String> {
    VIEWS.keys()
}

#[cfg(test)]
pub(super) fn pin_for(tool: &str) -> Option<&'static String> {
    VIEWS.keys().find(|pin| {
        pin.as_str() != BASH_STATUS_V1_PIN
            && view(pin)
                .and_then(|view| view.tool.as_ref())
                .is_some_and(|served| served.name == tool)
    })
}

#[cfg(test)]
#[path = "read_side/tests.rs"]
mod tests;
