use super::*;
use serde_json::json;

const READ_OTHER: &str = "github.repo.read_other";
// Computed outside this crate from the record in `read_other`, with sorted-key
// compact JSON and SHA-256, so an error in the loader's hashing can't hide here.
const READ_OTHER_DIGEST: &str = "1b3b9bbddcf689da0e448ed7718f2f1bbb7b4adf4724d113dcd89c790f490354";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn read_other() -> Value {
    json!({
        "kind": READ_OTHER,
        "fallback": true,
        "class": "read",
        "approval": "none",
        "identity": "agent",
        "ownership": null,
        "consent": null,
        "credential": {"github_permissions": {"contents": "read", "metadata": "read"}},
        "requests": [{"rest": {
            "host": "api.github.com",
            "method": "GET",
            "path": "/repos/{owner}/{repo}/{path*}"
        }}]
    })
}

/// The embedded vocabulary in the v1.3 format plus the fallback kind.
fn document() -> Value {
    let mut document: Value = serde_json::from_slice(BYTES).unwrap();
    document["kind"] = json!("github-vocabulary/v1.3");
    add_read(&mut document, read_other(), READ_OTHER_DIGEST);
    document
}

fn add_read(document: &mut Value, record: Value, digest: &str) {
    let id = record["kind"].clone();
    document["kinds"].as_array_mut().unwrap().push(record);
    document["actions"].as_array_mut().unwrap().push(json!({
        "id": id, "definition": [id], "definition_digest": digest, "effect": "read"
    }));
}

fn kind<'a>(document: &'a mut Value, id: &str) -> &'a mut Value {
    document["kinds"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|kind| kind["kind"] == id)
        .unwrap()
}

/// Recompute every digest after a test changed a kind, so that a load can fail
/// only for the change itself.
fn load(mut document: Value) -> Result<Vocabulary, String> {
    let kinds = document["kinds"].as_array().unwrap().clone();
    let matcher_version = document["matcher_version"].clone();
    for action in document["actions"].as_array_mut().unwrap() {
        let definition: Vec<_> = action["definition"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| kinds.iter().find(|kind| kind["kind"] == *id).unwrap())
            .collect();
        let canonical =
            serde_jcs::to_vec(&json!({"definition":definition,"matcher_version":matcher_version}))
                .unwrap();
        action["definition_digest"] = json!(format!("{:x}", Sha256::digest(canonical)));
    }
    Vocabulary::load(&serde_json::to_vec(&document).unwrap())
}

fn read(path_and_query: &str) -> Value {
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let query: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    json!({
        "action": "github.repo.get",
        "repository": "cortexkit/aft",
        "args": {"path": path, "query": query}
    })
}

fn selected<'a>(vocabulary: &'a Vocabulary, path: &str) -> Option<&'a str> {
    repo_get::selected_kind(&vocabulary.kinds, &read(path))
}

/// Reads that no kind in the embedded file covers.
fn uncovered() -> Vec<String> {
    let mut paths: Vec<String> = [
        "pulls",
        "pulls?state=all&head=a:b",
        "compare/a...b",
        "compare/v1.0:main...fork:topic",
        "check-suites/5",
        "actions/runs/5/attempts/1",
        "contents/.github/workflows?ref=x",
        "branches/main",
    ]
    .map(String::from)
    .into();
    paths.push(format!("git/trees/{SHA}:crates"));
    paths.push(format!("commits/{SHA}/pulls"));
    paths
}

/// Every repository GET kind of the embedded file with a path that fits it.
fn covered() -> Vec<(String, String)> {
    let mut paths = Vec::new();
    for kind in &loaded().unwrap().kinds {
        let rest = &kind["requests"][0]["rest"];
        let Some(suffix) = rest["path"]
            .as_str()
            .and_then(|path| path.strip_prefix("/repos/{owner}/{repo}/"))
            .filter(|_| kind["class"] == "read")
        else {
            continue;
        };
        let path = suffix
            .replace("{number}", "7")
            .replace("{id}", "42")
            .replace("{name}", "main")
            .replace("{ref*}", "heads/main");
        assert!(!path.contains('{'), "no example value for {path}");
        paths.push((path, kind["kind"].as_str().unwrap().to_string()));
    }
    assert_eq!(paths.len(), 27);
    paths
}

#[test]
fn reads_without_their_own_kind_use_the_fallback_and_its_digest() {
    let vocabulary = Vocabulary::load(&serde_json::to_vec(&document()).unwrap()).unwrap();
    for path in uncovered() {
        assert_eq!(selected(&vocabulary, &path), Some(READ_OTHER), "{path}");
        assert_eq!(
            vocabulary.read_request_digest(&read(&path)),
            Ok(Some(READ_OTHER_DIGEST)),
            "{path}"
        );
    }
}

#[test]
fn every_specific_kind_keeps_its_reads_and_its_digest() {
    let vocabulary = load(document()).unwrap();
    for (path, id) in covered() {
        assert_eq!(selected(&vocabulary, &path), Some(id.as_str()), "{path}");
        let digest = vocabulary.read_request_digest(&read(&path));
        assert_eq!(digest, read_request_digest(&read(&path)), "{path}");
        assert_eq!(
            digest,
            Ok(Some(
                loaded().unwrap().actions[&id].definition_digest.as_str()
            )),
            "{path}"
        );
    }
}

#[test]
fn the_embedded_vocabulary_still_refuses_what_it_does_not_name() {
    for path in uncovered().iter().map(String::as_str).chain([
        "issues/42?page=2",
        "pulls/7/files?state=all",
        "branches/feature%2Ftopic",
    ]) {
        assert_eq!(read_request_digest(&read(path)), Err(()), "{path}");
    }
}

#[test]
fn the_fallback_takes_a_read_whose_query_no_specific_kind_accepts() {
    let vocabulary = load(document()).unwrap();
    for path in ["issues/42?page=2", "pulls/7/files?state=all"] {
        assert_eq!(selected(&vocabulary, path), Some(READ_OTHER), "{path}");
    }
}

#[test]
fn a_restricted_kind_keeps_its_path_from_the_fallback() {
    for approval in [json!("denied"), json!("required"), Value::Null] {
        let mut document = document();
        kind(&mut document, "github.issue.get")["approval"] = approval.clone();
        let vocabulary = load(document).unwrap();
        assert_eq!(
            selected(&vocabulary, "issues/42?page=2"),
            None,
            "{approval}"
        );
        assert_eq!(
            vocabulary.read_request_digest(&read("issues/42?page=2")),
            Err(()),
            "{approval}"
        );
        assert_eq!(
            selected(&vocabulary, "issues/42"),
            Some("github.issue.get"),
            "a full match is the other side's decision: {approval}"
        );
        assert_eq!(selected(&vocabulary, "pulls"), Some(READ_OTHER));
    }
}

#[test]
fn a_get_kind_of_another_class_keeps_its_path_only_when_restricted() {
    let with = |method: &str, approval: &str| {
        let mut document = document();
        let mut other = read_other();
        other.as_object_mut().unwrap().remove("fallback");
        other["kind"] = json!("another.class");
        other["class"] = json!("speech");
        other["approval"] = json!(approval);
        other["requests"][0]["rest"]["method"] = json!(method);
        other["requests"][0]["rest"]["path"] = json!("/repos/{owner}/{repo}/pulls");
        document["kinds"].as_array_mut().unwrap().push(other);
        load(document).unwrap()
    };
    for (method, approval, expected) in [
        ("GET", "none", Some(READ_OTHER)),
        ("GET", "denied", None),
        ("GET", "required", None),
        // Creating a pull request may need approval while listing them doesn't.
        ("POST", "required", Some(READ_OTHER)),
    ] {
        let vocabulary = with(method, approval);
        for path in ["pulls", "pulls?state=all"] {
            assert_eq!(
                selected(&vocabulary, path),
                expected,
                "{method} {approval} {path}"
            );
        }
    }
}

#[test]
fn two_fitting_specific_kinds_stay_an_error_beside_a_fallback() {
    let mut document = document();
    let mut other = kind(&mut document, "github.issue.get").clone();
    other["kind"] = json!("another.kind");
    document["kinds"].as_array_mut().unwrap().push(other);
    let vocabulary = load(document).unwrap();
    assert_eq!(selected(&vocabulary, "issues/42"), None);
    assert_eq!(vocabulary.read_request_digest(&read("issues/42")), Err(()));
}

#[test]
fn unsafe_segments_and_long_paths_stay_refused_beside_a_fallback() {
    let vocabulary = load(document()).unwrap();
    for path in [
        "compare/main...feature%2Fx",
        "contents/a%5Cb",
        "contents/a\\b",
        "contents/..",
        "contents/%2e%2E/secrets",
        "contents/./a",
        "contents/%2e",
        "contents/a%00",
        "contents/a%0Ab",
        "contents/%7f",
        "contents//a",
        "contents/",
    ] {
        assert_eq!(selected(&vocabulary, path), None, "{path}");
    }
    let segment = |length| "a".repeat(length);
    assert_eq!(selected(&vocabulary, &segment(255)), Some(READ_OTHER));
    assert_eq!(selected(&vocabulary, &segment(256)), None);
    // The limit of 1024 bytes includes the separators.
    let four = vec![segment(255); 4].join("/");
    assert_eq!(
        selected(&vocabulary, &format!("{four}/")),
        None,
        "an empty segment"
    );
    let limit = [
        segment(255),
        segment(255),
        segment(255),
        segment(254),
        segment(1),
    ]
    .join("/");
    assert_eq!(limit.len(), 1024);
    assert_eq!(selected(&vocabulary, &limit), Some(READ_OTHER));
    assert_eq!(selected(&vocabulary, &format!("{four}/a")), None);
}

#[test]
fn writes_never_get_the_fallback() {
    let vocabulary = load(document()).unwrap();
    for request in [
        json!({"action": "issue transfer"}),
        json!({"action": "api:POST:/repos/*/*/pulls"}),
        json!({"action": "github.repo.get", "repository": "cortexkit/aft", "args": {"path": "pulls"}}),
        json!({"action": READ_OTHER}),
        json!({"verb": READ_OTHER}),
    ] {
        assert_eq!(vocabulary.write_digest(&request), None, "{request}");
    }
    assert!(vocabulary
        .write_digest(&json!({"action": "issue create"}))
        .is_some());
}

#[test]
fn the_fallback_member_is_part_of_the_definition_digest() {
    let mut document = document();
    kind(&mut document, READ_OTHER)
        .as_object_mut()
        .unwrap()
        .remove("fallback");
    assert_eq!(
        Vocabulary::load(&serde_json::to_vec(&document).unwrap()).err(),
        Some(format!("definition digest differs for {READ_OTHER}"))
    );
}

#[test]
fn formats_with_and_without_a_fallback_are_told_apart() {
    let mut without: Value = serde_json::from_slice(BYTES).unwrap();
    without["kind"] = json!("github-vocabulary/v1.3");
    assert!(load(without.clone()).is_ok());
    for format in ["github-vocabulary/v1.2", "github-vocabulary/v1.30"] {
        without["kind"] = json!(format);
        assert_eq!(
            load(without.clone()).err().as_deref(),
            Some("unexpected GitHub vocabulary format"),
            "{format}"
        );
    }
    for value in [json!(true), json!(false)] {
        let mut old = document();
        old["kind"] = json!("github-vocabulary/v1.1");
        kind(&mut old, READ_OTHER)["fallback"] = value;
        assert_eq!(
            load(old).err(),
            Some(format!(
                "kind {READ_OTHER} has a fallback member, which this vocabulary format doesn't define"
            ))
        );
    }
}

#[test]
fn an_invalid_fallback_invalidates_the_whole_vocabulary() {
    let error = |change: &dyn Fn(&mut Value)| {
        let mut document = document();
        change(kind(&mut document, READ_OTHER));
        load(document).err()
    };
    for value in [json!(false), json!(null), json!("true"), json!(1)] {
        assert_eq!(
            error(&|kind| kind["fallback"] = value.clone()),
            Some(format!("fallback of kind {READ_OTHER} must be true")),
            "{value}"
        );
    }
    assert_eq!(
        error(&|kind| kind["class"] = json!("speech")),
        Some(format!("fallback kind {READ_OTHER} must have class read"))
    );
    let one_get = Some(format!(
        "fallback kind {READ_OTHER} must have exactly one GET rule"
    ));
    assert_eq!(
        error(&|kind| {
            let rule = kind["requests"][0].clone();
            kind["requests"].as_array_mut().unwrap().push(rule);
        }),
        one_get
    );
    assert_eq!(
        error(&|kind| kind["requests"][0]["rest"]["method"] = json!("POST")),
        one_get
    );
    assert_eq!(
        error(&|kind| {
            kind["requests"] = json!([{"graphql": {"operation": "query", "fields": ["node"]}}])
        }),
        one_get
    );
    assert_eq!(error(&|kind| kind["requests"] = json!([])), one_get);

    let mut document = document();
    let mut second = read_other();
    second["kind"] = json!("github.repo.read_more");
    document["kinds"].as_array_mut().unwrap().push(second);
    assert_eq!(
        load(document).err().as_deref(),
        Some("kind github.repo.read_more is a second fallback")
    );
}
