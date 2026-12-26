//! What a root-confined session's catalog offers, and its texts.
//!
//! A confined call is refused every web address, GitHub discussion and outside
//! folder, so no text beside its tools may suggest one. The texts are the
//! ordinary ones with those parts cut out; nothing is worded anew.

use super::{CatalogPreset, CatalogTool};
use serde_json::Value;

/// The tools a confined `preset` catalog offers. Calls are admitted by
/// `remote_policy::confined_tool`, which is the same for every preset.
fn confined_tools(preset: CatalogPreset) -> &'static [&'static str] {
    match preset {
        CatalogPreset::Reader => &["read", "grep", "glob", "search", "outline", "zoom"],
        // Runners that launch confined workers write their prompts for these.
        _ => &["read", "grep", "glob", "outline"],
    }
}

/// An ordinary text and what is left of it in a confined session.
const CUTS: &[(&str, &str)] = &[
    // outline
    (
        "source code, documentation files, or remote URLs.",
        "source code and documentation files.",
    ),
    (
        "  • URL (http:// or https://) → fetch and outline a remote HTML/Markdown document\n",
        "",
    ),
    (
        "a file path, directory path, URL, or array of paths.",
        "a file path, directory path, or array of paths.",
    ),
    (
        "auto-detected: URLs by `http://`/`https://` prefix, directories by stat;",
        "auto-detected: directories by stat;",
    ),
    // zoom
    (
        " Mix files and URLs in one batch, for example `batch: [{ target: \"src/app.ts\", symbols: \"run\" }, { target: \"https://example.com/docs\", symbols: \"Overview\" }]`.",
        "",
    ),
    (
        " Each target is auto-detected as a file path or an HTTP/HTTPS URL.",
        "",
    ),
    (
        "One or more lookups; entries may mix file paths and URLs",
        "One or more lookups",
    ),
    (
        "File path (absolute or project-relative) or HTTP/HTTPS URL, auto-detected; issue://N or pr://N when GitHub reads are enabled",
        "File path (absolute or project-relative)",
    ),
    ("; URLs do not have revisions.", "."),
    // search
    (
        " Unindexed external folders use a bounded lexical fallback; filesystem roots, home and its ancestors are refused.",
        "",
    ),
    // the capability guide and the system text
    (", or the headings of a web page.", "."),
    (
        "**Web pages**: outline with a URL as target, then zoom on a heading.\n",
        "",
    ),
];

/// Keep the tools a confined session may use, with confined texts.
pub(super) fn narrow(tools: &mut Vec<CatalogTool>, preset: CatalogPreset) {
    let offered = confined_tools(preset);
    tools.retain(|tool| offered.contains(&tool.name.as_str()));
    for tool in tools {
        if let Some(description) = &mut tool.description {
            trim(description);
        }
        // Digests and call pins leave descriptions out, so they stay valid.
        trim_descriptions(&mut tool.input_schema);
    }
}

pub(super) fn trim(text: &mut String) {
    // Keep web advice out of confined guidance even if it came from a text override.
    for (ordinary, confined) in CUTS {
        if text.contains(ordinary) {
            *text = text.replace(ordinary, confined);
        }
    }
}

fn trim_descriptions(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            for (key, value) in fields {
                match value {
                    Value::String(text) if key == "description" => trim(text),
                    value => trim_descriptions(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(trim_descriptions),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn confined_catalog(preset: &str, revision_reads: bool) -> Value {
        let preset_name = CatalogPreset::parse("preset", Some(preset)).unwrap();
        super::super::catalog_for_confined_request(
            serde_json::from_value(json!({
                "preset": preset,
                "params": {"tools": confined_tools(preset_name)},
            }))
            .unwrap(),
            preset_name,
            &[],
            false,
            false,
            revision_reads,
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        )
        .unwrap()
    }

    fn names(catalog: &Value) -> Vec<&str> {
        catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn confined_texts_only_leave_parts_out() {
        for (ordinary, confined) in CUTS {
            // A list that lost its last item joins the last two with "and".
            let confined = confined.replace(" and ", ", ");
            let mut rest = ordinary.chars();
            assert!(
                confined.chars().all(|kept| rest.any(|c| c == kept)),
                "{confined:?} is not {ordinary:?} with parts left out"
            );
        }
    }

    #[test]
    fn confined_catalogs_do_not_mention_what_they_refuse() {
        for preset in ["worker", "reader"] {
            for revision_reads in [false, true] {
                let catalog = confined_catalog(preset, revision_reads);
                let text = catalog.to_string().replace(
                    // The one address a schema must carry names its dialect.
                    "https://json-schema.org/draft/2020-12/schema",
                    "",
                );
                for refused in [
                    "://", "URL", "url", "HTTP", "http", "issue", "GitHub", "web page", "remote ",
                    "external",
                ] {
                    assert!(!text.contains(refused), "{preset} {refused}: {text}");
                }
            }
        }
    }

    #[test]
    fn a_confined_reader_is_offered_more_than_a_confined_worker() {
        assert_eq!(
            names(&confined_catalog("worker", false)),
            ["read", "grep", "glob", "outline"]
        );
        assert_eq!(
            names(&confined_catalog("reader", false)),
            ["read", "grep", "glob", "search", "outline", "zoom"]
        );
    }

    #[test]
    fn a_confined_system_text_names_no_web_page() {
        let mut text =
            "First.\n**Web pages**: outline with a URL as target, then zoom on a heading.\nLast.\n"
                .to_owned();
        trim(&mut text);
        assert_eq!(text, "First.\nLast.\n");
    }
}
