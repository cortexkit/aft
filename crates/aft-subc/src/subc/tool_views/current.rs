use serde_json::json;

use super::{Shipped, ViewManifest};

/// The tool catalog the apps draw templates against. Every served view names it.
pub(in crate::subc) const CATALOG_DIGEST: &str =
    "sha256:91c70fc8da7937f8c1acfa4d7b41c0ac4a716fde3a224d14124b65bcaaedc0e1";

/// The catalog that added `ShellOutput` for live shell pages.
pub(in crate::subc) const SHELL_OUTPUT_CATALOG_DIGEST: &str =
    "sha256:fca1248f9ad2f6247c80fcb24fb139bd78605390c41e4b4c1de8df96a1e72ecb";

/// The catalog that added `FileContent` and named diffs.
pub(in crate::subc) const FILE_CONTENT_CATALOG_DIGEST: &str =
    "sha256:be97546e213cd7984b2d94765a2dbafcf33438dfa01e49d33c882f06db467654";

/// The catalog the earlier revisions named. The apps no longer draw it, but the
/// revisions built on it stay in each view's history unchanged, so every
/// revision number keeps the exact template it was published with.
pub(in crate::subc) const PREVIOUS_CATALOG_DIGEST: &str =
    "sha256:f144092fdccf4813f84f84f034356532bc6770e7ae63dce3bf0fc2f7600f20d3";

pub(in crate::subc) fn redeclare(template: &mut serde_json::Value, digest: &str) {
    template["catalog"]["digest"] = json!(digest);
}

pub(super) fn append(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("shipped view").clone();
    for slot in ["row", "page"] {
        redeclare(&mut manifest.template[slot], PREVIOUS_CATALOG_DIGEST);
    }
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn append_file_page(entry: &mut Shipped) {
    let page = match entry.tool.name.as_str() {
        "edit" => include_str!("edit-clipped.page.ui"),
        "write" => include_str!("write-rev7.page.ui"),
        "apply_patch" => include_str!("patch-rev7.page.ui"),
        _ => return,
    };
    let mut manifest = entry.history.last().expect("shipped file view").clone();
    manifest.template["page"]["source"] = json!(page);
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn append_bash_row(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("redeclared bash view").clone();
    manifest.template["row"]["source"] = json!(with_bash_title(include_str!("bash.row.ui")));
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn append_bash_neutral_stop(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("shipped bash view").clone();
    manifest.template["row"]["source"] =
        json!(with_bash_title(include_str!("bash-neutral-stop.row.ui")));
    let page = if manifest
        .record_schema
        .completion_fields
        .contains_key("tail")
    {
        include_str!("bash-v2.page.ui")
    } else {
        include_str!("bash.page.ui")
    };
    manifest.template["page"]["source"] = json!(page);
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

/// Adds the revision that moved a view onto the file content catalog. Write and
/// patch pages changed in the same revision, since they use
/// parts only this catalog has: a write page shows the written file with
/// `FileContent`, and a page about two or more files names each file in its
/// `Diff`.
pub(super) fn append_file_content_catalog(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("served view").clone();
    for slot in ["row", "page"] {
        redeclare(&mut manifest.template[slot], FILE_CONTENT_CATALOG_DIGEST);
    }
    let page = match entry.tool.name.as_str() {
        "write" => Some(include_str!("write-rev8.page.ui")),
        "apply_patch" => Some(include_str!("patch-rev8.page.ui")),
        _ => None,
    };
    if let Some(page) = page {
        manifest.template["page"]["source"] = json!(page);
    }
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn append_current_file_page(entry: &mut Shipped) {
    let page = match entry.tool.name.as_str() {
        "write" => include_str!("write-clipped.page.ui"),
        "patch" | "apply_patch" => include_str!("patch-prefixed.page.ui"),
        _ => return,
    };
    let mut manifest = entry.history.last().expect("shipped file view").clone();
    manifest.template["page"]["source"] = json!(page);
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn append_shell_output_catalog(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("served view").clone();
    for slot in ["row", "page"] {
        redeclare(&mut manifest.template[slot], SHELL_OUTPUT_CATALOG_DIGEST);
    }
    if entry.tool.name == "bash" {
        let tail = if manifest
            .record_schema
            .completion_fields
            .contains_key("tail")
        {
            "{Each(view.completion.tail ?? [], \"line\", <ToolText font=\"mono\" maxLines={1} tone={line.tone ?? \"neutral\"} text={line.text} />)}"
        } else {
            ""
        };
        manifest.template["page"]["source"] =
            json!(include_str!("bash-shell-output.page.ui").replace("$BASH_COMPLETION_TAIL", tail));
    }
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn move_to_current_catalog(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("served view").clone();
    for slot in ["row", "page"] {
        redeclare(&mut manifest.template[slot], CATALOG_DIGEST);
    }
    match entry.tool.name.as_str() {
        "bash" => {
            // Without a blank line between declarations, the checker counts
            // their intervening line breaks as content before ToolHeader.
            let row = manifest.template["row"]["source"].as_str().unwrap();
            manifest.template["row"]["source"] = json!(row.replace("\nexport", "\n\nexport"));
            let page = manifest.template["page"]["source"].as_str().unwrap();
            manifest.template["page"]["source"] = json!(page
                .replace(" maxLines={1}", "")
                .replace(" maxLines={40}", ""));
        }
        "edit" | "write" => {
            manifest.template["row"]["source"] = json!(include_str!("edit.row.ui"));
            let page = if entry.tool.name == "edit" {
                include_str!("edit.page.ui")
            } else {
                include_str!("write.page.ui")
            };
            manifest.template["page"]["source"] = json!(page);
        }
        "patch" | "apply_patch" => {
            manifest.template["row"]["source"] = json!(include_str!("patch.row.ui"));
            manifest.template["page"]["source"] = json!(include_str!("patch.page.ui"));
        }
        _ => {}
    }
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

/// Keeps adjacent declarations out of occipital-lang 0.1.19's row-block parser.
/// Earlier history remains byte-identical; only the newly served revision changes.
pub(super) fn append_declaration_spacing(entry: &mut Shipped) {
    let mut manifest = entry.history.last().expect("served view").clone();
    for slot in ["row", "page"] {
        let source = manifest.template[slot]["source"].as_str().unwrap();
        manifest.template[slot]["source"] = json!(separate_declarations(source));
    }
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn separate_declarations(source: &str) -> String {
    let lines: Vec<_> = source.split('\n').collect();
    let mut separated = String::with_capacity(source.len());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        separated.push_str(line);
        if line.starts_with("export const ") {
            let next = (index + 1..lines.len()).find(|next| !lines[*next].trim().is_empty());
            if next.is_some_and(|next| lines[next].starts_with("export const ")) {
                separated.push_str("\n\n");
                index = next.unwrap();
                continue;
            }
        }
        if index + 1 < lines.len() {
            separated.push('\n');
        }
        index += 1;
    }
    separated
}

pub(super) fn use_hashline_edit_templates(manifest: &mut ViewManifest) {
    manifest.template["row"]["source"] = json!(include_str!("hashline-edit.row.ui"));
    manifest.template["page"]["source"] = json!(include_str!("hashline-edit.page.ui"));
    // Apps hold these templates as revision 13, so the number stays fixed when
    // the plain edit page, which this manifest starts from, gains a revision.
    // Raise it whenever a hashline template changes.
    manifest.template_revision = 13;
}

/// Adds the revision that says an edit's diff isn't available, without claiming
/// that one was kept earlier. Only the edit page draws this line.
pub(super) fn append_edit_unavailable_diff(entry: &mut Shipped) {
    if entry.tool.name != "edit" {
        return;
    }
    let mut manifest = entry.history.last().expect("served edit view").clone();
    manifest.template["page"]["source"] = json!(include_str!("edit-unavailable-diff.page.ui"));
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(super) fn append_bash_detail_output(entry: &mut Shipped) {
    append_bash_page(entry, include_str!("bash-retained-output.page.ui"));
}

/// Adds the revision that warns when the page shows retained output whose end
/// `cut_detail` or the producer's bounded read removed.
pub(super) fn append_bash_shortened_notice(entry: &mut Shipped) {
    append_bash_page(entry, include_str!("bash-shortened-output.page.ui"));
}

fn append_bash_page(entry: &mut Shipped, page: &str) {
    if entry.tool.name != "bash" {
        return;
    }
    let mut manifest = entry.history.last().expect("served bash view").clone();
    let has_tail = manifest
        .record_schema
        .completion_fields
        .contains_key("tail");
    let (tail, has_tail_expression) = if has_tail {
        (
            "{Each(view.completion.tail ?? [], \"line\", <ToolText font=\"mono\" tone={line.tone ?? \"neutral\"} text={line.text} />)}",
            "Count(view.completion.tail ?? []) > 0",
        )
    } else {
        ("", "false")
    };
    manifest.template["page"]["source"] = json!(page
        .replace("$BASH_COMPLETION_TAIL", tail)
        .replace("$BASH_HAS_TAIL", has_tail_expression));
    manifest.template_revision += 1;
    entry.history.push(manifest);
}

pub(in crate::subc) fn with_bash_title(template: &str) -> String {
    // Sessions and apps pin the bash row view's template digest. Expanding the
    // shared title in place leaves the row's hashed template source byte-identical.
    let prelude = include_str!("bash-title.ui");
    let body = template.replace(
        "$BASH_TITLE",
        "input.description ?? (hasRest ? rest : input.command)",
    );
    format!("{prelude}\n{body}")
}
