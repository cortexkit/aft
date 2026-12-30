use serde_json::{json, Value};

use super::{cut_detail, fields, size};

pub(in crate::subc::rich_ui) fn with_file_origin(
    record: &mut Value,
    detail: Option<Value>,
    limit: usize,
) -> Option<Value> {
    let origin = fields::take_file_origin(record);
    let mut detail = detail.unwrap_or_else(|| json!({}));
    detail.as_object_mut()?.extend(origin);
    // The address is added after the list producer budgets its rows. Drop
    // the optional claim before letting that extra cost evict any rows.
    if detail.get("wholeOutput").is_some() && size(&detail) > limit {
        detail.as_object_mut()?.remove("wholeOutput");
    }
    cut_detail(detail, limit)
}

/// A file link must keep its whole path. Search and grep also keep every hit
/// in a file together; the original tool output is still shown below the list.
pub(super) fn cut_file_list(mut body: Value, limit: usize) -> Option<Value> {
    let mut omitted = body["omittedItems"].as_u64().unwrap_or(0);
    body["truncated"] = json!(true);
    body["omittedItems"] = json!(omitted);
    while size(&body) > limit {
        omitted += if let Some(files) = body.get_mut("files").and_then(Value::as_array_mut) {
            let file = files.pop()?;
            file["hits"]
                .as_array()
                .or_else(|| file["results"].as_array())
                .map_or(1, |rows| rows.len() as u64)
        } else if let Some(names) = body.get_mut("names").and_then(Value::as_array_mut) {
            names.pop()?;
            1
        } else {
            let targets = body["targets"].as_array_mut()?;
            let target = targets.last_mut()?;
            if let Some(files) = target["files"]
                .as_array_mut()
                .filter(|files| !files.is_empty())
            {
                let file = files.last_mut()?;
                if file["symbols"].as_array_mut().and_then(Vec::pop).is_none() {
                    files.pop()?;
                }
            } else {
                targets.pop()?;
            }
            1
        };
        body["omittedItems"] = json!(omitted);
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_output_yields_to_the_origin_without_cutting_any_names() {
        let mut record = json!({"root":"/project"});
        let detail = json!({"names":["src/a.rs"],"wholeOutput":true});
        let expected = json!({"root":"/project","names":["src/a.rs"]});
        let limit = size(&expected);
        assert_eq!(
            with_file_origin(&mut record, Some(detail), limit),
            Some(expected)
        );
    }
}
