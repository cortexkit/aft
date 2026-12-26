use serde_json::json;

/// The tool catalog the apps draw templates against. Every served view names it.
pub(in crate::subc) const CATALOG_DIGEST: &str =
    "sha256:91c70fc8da7937f8c1acfa4d7b41c0ac4a716fde3a224d14124b65bcaaedc0e1";

/// The catalog the notice fixture names when testing an older phone view.
#[cfg(test)]
pub(in crate::subc) const FILE_CONTENT_CATALOG_DIGEST: &str =
    "sha256:be97546e213cd7984b2d94765a2dbafcf33438dfa01e49d33c882f06db467654";

/// The first catalog migration of the published notice views.
pub(in crate::subc) const PREVIOUS_CATALOG_DIGEST: &str =
    "sha256:f144092fdccf4813f84f84f034356532bc6770e7ae63dce3bf0fc2f7600f20d3";

pub(in crate::subc) fn redeclare(template: &mut serde_json::Value, digest: &str) {
    template["catalog"]["digest"] = json!(digest);
}

// Keep adjacent declaration lines out of the tool row's rendered content.
#[cfg(test)]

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
