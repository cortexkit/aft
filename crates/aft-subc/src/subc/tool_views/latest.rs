use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use cortexkit_role_tool_provider::catalog::CatalogTool;
use serde_json::{json, Value};

use super::{current, read_side, served::Template, BASH_SEMANTICS};
use crate::subc::rich_ui::records;

struct FileFamily {
    family: &'static str,
    row: &'static str,
    page: &'static str,
}

const FILES: [FileFamily; 4] = [
    FileFamily {
        family: "edit",
        row: include_str!("edit.row.ui"),
        page: include_str!("edit-unavailable-diff.page.ui"),
    },
    FileFamily {
        family: "hashline-edit",
        row: include_str!("hashline-edit.row.ui"),
        page: include_str!("hashline-edit.page.ui"),
    },
    FileFamily {
        family: "patch",
        row: include_str!("patch.row.ui"),
        page: include_str!("patch.page.ui"),
    },
    FileFamily {
        family: "write",
        row: include_str!("edit.row.ui"),
        page: include_str!("write.page.ui"),
    },
];

pub(super) fn family(tool: &CatalogTool) -> Option<&'static str> {
    Some(match tool.name.as_str() {
        "bash" if tool.semantics == BASH_SEMANTICS => "bash-tail",
        "bash" => "bash",
        "edit" if tool.input_schema["properties"].get("patch").is_some() => "hashline-edit",
        "edit" => "edit",
        "apply_patch" | "patch" => "patch",
        "write" => "write",
        name => read_side::family(name)?,
    })
}

pub(super) fn families() -> impl Iterator<Item = (&'static str, Template, RecordSchema)> {
    FILES
        .iter()
        .map(|file| {
            let template = Template::new(json!({
                "row": document("tool_row", file.row),
                "page": document("tool_page", &file.page.replace("$FILE_LINKS", include_str!("changed-files.links.ui").trim_end())),
            }));
            (file.family, template, records::files_schema())
        })
        .chain([false, true].map(bash))
        .chain(read_side::families())
}

pub(super) fn document(profile: &str, source: &str) -> Value {
    json!({
        "schema": "occipital.template/1",
        "profile": profile,
        "executionDialect": "1.0",
        "catalog": {"version": "1.1", "digest": current::CATALOG_DIGEST},
        "reads": [],
        "source": source,
    })
}

fn bash(has_tail: bool) -> (&'static str, Template, RecordSchema) {
    let mut schema = records::bash_schema();
    let (family, tail, has_tail_expression) = if has_tail {
        schema.revision = 2;
        schema
            .completion_fields
            .insert("tail".into(), FieldKind::TextLines);
        (
            "bash-tail",
            "{Each(view.completion.tail ?? [], \"line\", <ToolText font=\"mono\" tone={line.tone ?? \"neutral\"} text={line.text} />)}",
            "Count(view.completion.tail ?? []) > 0",
        )
    } else {
        ("bash", "", "false")
    };
    let row = current::separate_declarations(&current::with_bash_title(include_str!(
        "bash-neutral-stop.row.ui"
    )));
    let page = include_str!("bash-shortened-output.page.ui")
        .replace("$BASH_COMPLETION_TAIL", tail)
        .replace("$BASH_HAS_TAIL", has_tail_expression);
    let template = Template::new(json!({
        "row": document("tool_row", &row),
        "page": document("tool_page", &page),
    }));
    (family, template, schema)
}
