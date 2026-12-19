use std::cmp::Reverse;
use std::collections::HashMap;

use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

/// Decode saved JSON that may predate the rename from Relaxed to Standard.
/// Only the given paths are eligible. Configuration files use the retired-key
/// migration instead so their operators still get a notice.
pub fn decode<T: DeserializeOwned>(json: &str, mode_paths: &[&[&str]]) -> serde_json::Result<T> {
    let original_error = match serde_json::from_str(json) {
        Ok(decoded) => return Ok(decoded),
        Err(error) => error,
    };

    let mut ranges: Vec<_> = mode_paths
        .iter()
        .filter_map(|path| raw_at_path(json, path))
        .filter(|raw| *raw == r#""relaxed""#)
        .map(|raw| {
            // RawValue borrows a slice of the input, including its JSON quotes.
            let start = raw.as_ptr() as usize - json.as_ptr() as usize;
            start..start + raw.len()
        })
        .collect();
    if ranges.is_empty() {
        return Err(original_error);
    }

    // Replace from right to left so earlier byte offsets remain valid. Keep the
    // rest verbatim: reserializing a JSON map would hide duplicate fields from
    // the typed decoder.
    ranges.sort_unstable_by_key(|range| Reverse(range.start));
    ranges.dedup();
    let mut translated = json.to_owned();
    for range in ranges {
        translated.replace_range(range, r#""standard""#);
    }
    serde_json::from_str(&translated)
}

fn raw_at_path<'a>(mut json: &'a str, path: &[&str]) -> Option<&'a str> {
    for field in path {
        let fields: HashMap<String, &'a RawValue> = serde_json::from_str(json).ok()?;
        json = fields.get(*field)?.get();
    }
    Some(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxMode;

    #[test]
    fn persisted_config_translation_preserves_typed_validation() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Saved {
            mode: SandboxMode,
        }

        let paths: &[&[&str]] = &[&["mode"]];
        assert_eq!(
            decode::<Saved>(r#"{"mode":"relaxed"}"#, paths)
                .unwrap()
                .mode,
            SandboxMode::Standard
        );
        for (json, reason) in [
            (r#"{"mode":"strict","mode":"relaxed"}"#, "duplicate field"),
            (r#"{"mode":"relaxed","extra":true}"#, "unknown field"),
            (r#"{"mode":"future"}"#, "unknown variant `future`"),
        ] {
            let error = decode::<Saved>(json, paths).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
}
