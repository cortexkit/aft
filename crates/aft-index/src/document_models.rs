//! Select document models by their advertised task and purpose, not by model ID.

use std::collections::HashSet;

use serde_json::Value;

pub(crate) fn select<'a>(
    rows: &'a [Value],
    task: &str,
    accept_unspecified_purpose: bool,
    usable: impl Fn(&Value) -> bool,
) -> Option<&'a Value> {
    let candidates = |explicit: bool| {
        rows.iter().filter(move |row| {
            row["task"] == task
                && if explicit {
                    row["suited_for"]
                        .as_array()
                        .is_some_and(|purposes| purposes.iter().any(|purpose| purpose == "text"))
                } else {
                    row.get("suited_for").is_none()
                }
        })
    };
    let mut matching = candidates(true).filter(|row| usable(row)).peekable();
    let mut legacy;
    let selected: &mut dyn Iterator<Item = &Value> = if matching.peek().is_some() {
        &mut matching
    } else if accept_unspecified_purpose {
        legacy = candidates(false).filter(|row| usable(row));
        &mut legacy
    } else {
        return None;
    };
    let first = selected.next()?;
    let Some(second) = selected.next() else {
        return Some(first);
    };
    // When several rows qualify, only the engine can say which model is the default.
    let mut defaults = [first, second]
        .into_iter()
        .chain(selected)
        .filter(|row| row["default_for_task"] == task || row["default_for_task"] == true);
    let default = defaults.next()?;
    defaults.next().is_none().then_some(default)
}

pub(crate) fn embed_query(template: &str, question: &str) -> Option<String> {
    let (before, after) = template.split_once("{text}")?;
    if after.contains("{text}") {
        return None;
    }
    let task = "Find passages that answer the question.";
    // Replace placeholders in the template only; the question is literal text.
    Some(format!(
        "{}{question}{}",
        before.replace("{task}", task),
        after.replace("{task}", task)
    ))
}

pub(crate) fn reranks_without_language_hint(row: &Value, catalog: &[Value]) -> bool {
    let languages = row.get("languages").or_else(|| {
        let lane = row["model_id"].as_str().or_else(|| row["model"].as_str())?;
        catalog
            .iter()
            .find(|entry| {
                entry["id"] == lane
                    || entry["backends"].as_array().is_some_and(|backends| {
                        backends.iter().any(|backend| backend["lane_id"] == lane)
                    })
            })?
            .get("languages")
    });
    // AFT cannot reliably identify the language of a short question. Use the
    // word/meaning order instead of guessing for a narrowly trained model.
    languages.is_none_or(|languages| {
        languages.as_array().is_some_and(|languages| {
            languages
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|language| !language.is_empty())
                .map(str::to_ascii_lowercase)
                .collect::<HashSet<_>>()
                .len()
                >= 10
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn document_models_prefer_a_text_label_and_never_choose_by_name() {
        let rows = [
            json!({"task":"embed", "model_id":"bekko-embedding-a25m", "suited_for":["code"]}),
            json!({"task":"embed", "model_id":"some-legacy-model", "default_for_task":"embed"}),
            json!({"task":"embed", "model_id":"random", "suited_for":["code","text"]}),
            json!({"task":"rerank", "model_id":"some-legacy-reranker"}),
        ];
        assert_eq!(select(&rows, "embed", true, |_| true), Some(&rows[2]));
        assert_eq!(select(&rows[..2], "embed", true, |_| true), Some(&rows[1]));
        assert_eq!(select(&rows, "rerank", false, |_| true), None);
        assert_eq!(select(&rows[..1], "embed", true, |_| true), None);
    }

    #[test]
    fn document_models_do_not_make_up_a_default() {
        let rows = [
            json!({"task":"rerank", "model_id":"z", "suited_for":["text"]}),
            json!({"task":"rerank", "model_id":"a", "suited_for":["text"]}),
        ];
        assert_eq!(select(&rows, "rerank", false, |_| true), None);
        let [first, mut second] = rows;
        second["default_for_task"] = json!("rerank");
        let rows = [first, second];
        assert_eq!(select(&rows, "rerank", false, |_| true), Some(&rows[1]));
    }

    #[test]
    fn document_models_require_ten_distinct_declared_languages_to_rerank_without_a_hint() {
        let languages = ["en", "de", "tr", "el", "fr", "ja", "it", "pt", "es", "nl"];
        assert!(reranks_without_language_hint(&json!({}), &[]));
        assert!(reranks_without_language_hint(
            &json!({"languages": languages}),
            &[],
        ));
        assert!(!reranks_without_language_hint(
            &json!({"languages": languages[..9]}),
            &[],
        ));
        assert!(!reranks_without_language_hint(
            &json!({"languages": ["en", " EN ", "", "en", "en", "en", "en", "en", "en", "en"]}),
            &[],
        ));
    }

    #[test]
    fn document_query_template_is_applied_once_to_the_literal_question() {
        let query = "What does {task} mean?";
        assert_eq!(
            embed_query("Instruct: {task}\nQuery:{text}", query).as_deref(),
            Some("Instruct: Find passages that answer the question.\nQuery:What does {task} mean?")
        );
        assert_eq!(embed_query("{text} and {text}", query), None);
    }
}
