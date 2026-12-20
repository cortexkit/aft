use serde_json::{json, Value};

/// Adds build provenance to the offline manifest without changing the HELLO.
pub(crate) fn build(revision: Option<&str>, absence_reason: Option<&str>) -> Value {
    let mut manifest = serde_json::to_value(aft::subc::manifest::build_manifest())
        .expect("serialize AFT manifest");
    let provenance = match (revision, absence_reason) {
        (_, Some(reason)) if !reason.is_empty() => {
            json!({"build_git_sha_absence_reason": reason})
        }
        (Some(sha), _)
            if sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            json!({"build_git_sha": sha})
        }
        _ => json!({"build_git_sha_absence_reason": "unknown"}),
    };
    manifest["provenance"] = provenance;
    manifest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_manifest_provenance_shapes() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let base = serde_json::to_value(aft::subc::manifest::build_manifest()).unwrap();
        for (revision, reason, expected) in [
            (Some(sha), None, json!({"build_git_sha": sha})),
            (
                None,
                None,
                json!({"build_git_sha_absence_reason": "unknown"}),
            ),
            (
                Some(sha),
                Some("dirty_tree"),
                json!({"build_git_sha_absence_reason": "dirty_tree"}),
            ),
            (
                Some("not-a-sha"),
                None,
                json!({"build_git_sha_absence_reason": "unknown"}),
            ),
        ] {
            let mut actual = build(revision, reason);
            assert_eq!(actual["provenance"], expected);
            actual.as_object_mut().unwrap().remove("provenance");
            assert_eq!(actual, base);
        }
    }
}
