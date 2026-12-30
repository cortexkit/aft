use super::*;
use serde_json::json;
use std::collections::BTreeSet;

const READ_OTHER: &str = "github.repo.read_other";
const READ_OTHER_DIGEST: &str = "04419c85b09e95dc34f4cd04bfb5fdf4d0611e1139295af761cde7a47268a083";
/// The vocabulary that shipped before the fallback kind existed.
const V1_1: &[u8] = include_bytes!("../../../fixtures/gh_shim/github-vocabulary-v1.1.json");
/// The vocabulary v1.3, from before there were kinds that name what is denied.
const V1_3: &[u8] = include_bytes!("../../../fixtures/gh_shim/github-vocabulary-v1.3.json");
/// The vocabulary v1.5 that preceded the comment deletion actions.
const V1_5: &[u8] = include_bytes!("../../../fixtures/gh_shim/github-vocabulary-v1.5.json");
const V1_6: &[u8] = include_bytes!("../../../fixtures/gh_shim/github-vocabulary-v1.6.json");
/// Repository reads with the kind they select, or "refused". The provider runs
/// the same file against its own matcher. It was written for v1.3; none of its
/// reads has a path that a later vocabulary denies.
const SELECTION: &str = include_str!("../../../fixtures/gh_shim/github-read-selection-v1.3.json");

/// The embedded vocabulary, for tests that change one kind in it.
fn document() -> Value {
    serde_json::from_slice(BYTES).unwrap()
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

fn selection_cases() -> Vec<Value> {
    let selection: Value = serde_json::from_str(SELECTION).unwrap();
    assert_eq!(
        selection["vocabulary_sha256"],
        format!("{:x}", Sha256::digest(V1_3))
    );
    let cases = selection["cases"].as_array().unwrap();
    cases
        .iter()
        .map(|case| {
            json!({
                "expected": case["expected"],
                "request": {
                    "action": "github.repo.get",
                    "repository": selection["repository"],
                    "args": {"path": case["path"], "query": case["query"]}
                }
            })
        })
        .collect()
}

#[test]
fn the_embedded_vocabulary_selects_the_listed_kind_for_every_read() {
    let mut kinds = std::collections::BTreeSet::new();
    for case in selection_cases() {
        let request = &case["request"];
        let path_accepted =
            serde_json::from_value::<crate::gh_shim::read_contract::Request>(request.clone())
                .unwrap()
                .validate()
                .is_ok();
        let digest = path_accepted
            .then(|| read_request_digest(request).ok().flatten())
            .flatten();
        let expected = case["expected"].as_str().unwrap();
        if expected == "refused" {
            assert_eq!(digest, None, "{request}");
            continue;
        }
        kinds.insert(expected.to_string());
        let pinned = if expected == READ_OTHER {
            READ_OTHER_DIGEST
        } else {
            loaded().unwrap().actions[expected]
                .definition_digest
                .as_str()
        };
        assert_eq!(digest, Some(pinned), "{request}");
        // The empty path names the repository itself and has a fixed action.
        if request["args"]["path"] != "" {
            assert_eq!(
                repo_get::selected_kind(&loaded().unwrap().kinds, request),
                Some(expected),
                "{request}"
            );
        }
    }
    // Pre-read-only kinds have no standalone read action, so they are not
    // expected to be named by a read-selection case of their own.
    for kind in &loaded().unwrap().kinds {
        let in_repository = kind["requests"][0]["rest"]["path"]
            .as_str()
            .is_some_and(|path| path.starts_with("/repos/"));
        let id = kind["kind"].as_str().unwrap();
        if kind["class"] == "read" && in_repository && loaded().unwrap().actions.contains_key(id) {
            assert!(kinds.contains(id), "no listed read selects {id}");
        }
    }
}

#[test]
fn every_read_and_write_that_had_a_digest_before_the_fallback_keeps_it() {
    use crate::gh_shim::plexus_contract_judge::{load_vectors, ContractExpect};

    assert_eq!(
        format!("{:x}", Sha256::digest(V1_1)),
        "28969cee3d732f0eb54e6c015199489d8c12bac4a060d756130b4a17c0056b7e"
    );
    let before = Vocabulary::load(V1_1).unwrap();
    let now = loaded().unwrap();
    assert_eq!(before.actions.len(), 56);
    for (id, action) in &before.actions {
        assert_eq!(
            now.actions[id].definition_digest, action.definition_digest,
            "{id}"
        );
        assert_eq!(now.actions[id].effect, action.effect, "{id}");
    }
    let mut reads = 0;
    for case in selection_cases() {
        let request = &case["request"];
        match before.read_request_digest(request) {
            Ok(digest) => {
                assert!(digest.is_some());
                assert_eq!(read_request_digest(request), Ok(digest), "{request}");
                reads += 1;
            }
            Err(()) => assert!(
                case["expected"] == READ_OTHER || case["expected"] == "refused",
                "{request}"
            ),
        }
    }
    assert!(reads >= 28, "{reads}");
    for (id, args) in [
        ("github.search.code", json!({"q": "needle"})),
        ("github.search.issues", json!({"q": "needle"})),
        ("github.actions.job_log", json!({"job_id": 42})),
    ] {
        let request = json!({"action": id, "repository": "cortexkit/aft", "args": args});
        let digest = before.read_request_digest(&request);
        assert!(matches!(digest, Ok(Some(_))), "{id}");
        assert_eq!(read_request_digest(&request), digest, "{id}");
    }
    let mut writes = 0;
    for vector in load_vectors() {
        // Writes on test runs came later than the vocabulary before the fallback.
        let new = write_action::from_request(&vector.request)
            .is_some_and(|id| id.starts_with("github.actions."));
        let digest = before.write_digest(&vector.request);
        if new {
            assert_eq!(digest, None, "{}", vector.name);
            continue;
        }
        assert_eq!(write_digest(&vector.request), digest, "{}", vector.name);
        if vector.expect == ContractExpect::Accepted {
            assert!(digest.is_some(), "{}", vector.name);
            writes += 1;
        }
    }
    assert!(writes > 0);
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
        let mut other = kind(&mut document, READ_OTHER).clone();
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
    let mut without: Value = serde_json::from_slice(V1_1).unwrap();
    without["kind"] = json!("github-vocabulary/v1.3");
    assert!(load(without.clone()).is_ok());
    for format in [
        "github-vocabulary/v1.2",
        "github-vocabulary/v1.30",
        "github-vocabulary/v1.8",
    ] {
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

/// Every path of the six denied kinds, one for each rule in the vocabulary.
const DENIED: &[(&str, &[&str])] = &[
    (
        "github.denied.access",
        &[
            "collaborators",
            "collaborators/octocat",
            "invitations",
            "keys",
            "keys/1",
            "teams",
        ],
    ),
    ("github.denied.hooks", &["hooks", "hooks/1/deliveries"]),
    (
        "github.denied.runners",
        &["actions/runners", "actions/runners/1/labels"],
    ),
    (
        "github.denied.secrets",
        &[
            "actions/secrets",
            "actions/secrets/TOKEN",
            "actions/organization-secrets",
            "actions/variables",
            "actions/variables/NAME",
            "actions/organization-variables",
            "dependabot/secrets",
            "dependabot/secrets/TOKEN",
            "codespaces/secrets",
            "codespaces/secrets/TOKEN",
            "environments",
            "environments/live/secrets/TOKEN",
        ],
    ),
    (
        "github.denied.security_findings",
        &[
            "secret-scanning/alerts",
            "code-scanning/alerts/1",
            "dependabot/alerts",
            "dependabot/alerts/1",
            "security-advisories",
            "security-advisories/GHSA-1",
            "vulnerability-alerts",
            "private-vulnerability-reporting",
        ],
    ),
    ("github.denied.traffic", &["traffic/views"]),
];

#[test]
fn a_read_of_each_denied_kind_is_refused_whatever_its_query_is() {
    let vocabulary = loaded().unwrap();
    let before = Vocabulary::load(V1_3).unwrap();
    let mut listed = BTreeMap::new();
    for kind in vocabulary
        .kinds
        .iter()
        .filter(|kind| kind["class"] == "denied")
    {
        let rules = kind["requests"].as_array().unwrap().len();
        listed.insert(kind["kind"].as_str().unwrap(), rules);
    }
    let tested = DENIED.iter().map(|(id, paths)| (*id, paths.len()));
    assert_eq!(listed, tested.collect::<BTreeMap<_, _>>());
    for (id, paths) in DENIED {
        for path in *paths {
            let encoded = path.replacen('e', "%65", 1);
            for path in [
                path.to_string(),
                format!("{path}?per_page=100"),
                format!("{path}?anything=else"),
                encoded,
            ] {
                let request = read(&path);
                assert_eq!(
                    before.read_request_digest(&request),
                    Ok(Some(READ_OTHER_DIGEST)),
                    "the fallback would take {path}"
                );
                assert!(denies_read(&request), "{path}");
                assert_eq!(read_request_digest(&request), Err(()), "{path}");
                assert_eq!(selected(vocabulary, &path), None, "{path}");
            }
        }
        let named = json!({"action": id, "repository": "cortexkit/aft", "args": {}});
        assert_eq!(read_request_digest(&named), Err(()), "{id}");
        assert!(!vocabulary.actions.contains_key(*id), "{id}");
    }
}

#[test]
fn a_read_beside_a_denied_path_still_goes_through() {
    let vocabulary = loaded().unwrap();
    for path in [
        "actions/artifacts/1/zip",
        "tarball/main",
        "installation",
        "branches/main",
        "rules/branches/main",
        "contents/keys",
    ] {
        let request = read(path);
        assert!(!denies_read(&request), "{path}");
        assert_eq!(selected(vocabulary, path), Some(READ_OTHER), "{path}");
        assert_eq!(
            read_request_digest(&request),
            Ok(Some(READ_OTHER_DIGEST)),
            "{path}"
        );
    }
    // Pre-read-only kinds (no standalone action) are found by the raw matcher,
    // but a `github.repo.get` read keeps its fallback digest and still goes through.
    for (path, pre_read_kind) in [
        (
            "collaborators/octocat/permission",
            "github.collaborator_permission.get",
        ),
        ("pulls/comments/123", "github.review_comment.get"),
    ] {
        assert_eq!(selected(vocabulary, path), Some(pre_read_kind), "{path}");
        let request = read(path);
        assert!(!denies_read(&request), "{path}");
        assert_eq!(
            read_request_digest(&request),
            Ok(Some(READ_OTHER_DIGEST)),
            "{path}"
        );
    }
    assert_eq!(selected(vocabulary, "issues/42"), Some("github.issue.get"));
}

/// v1.6 keeps every v1.5 action, kind and group unchanged and adds only the
/// comment deletion group, its two write actions and their four request kinds.
/// Every existing action resolves to the same definition and digest.
#[test]
fn v1_6_preserves_every_v1_5_action_and_adds_comment_deletion() {
    assert_eq!(
        format!("{:x}", Sha256::digest(V1_5)),
        "0c28061ded9c6217d032a0fcb8356bfa7b3852ae1807258ca4fa82c3cda5eab9"
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(V1_6)),
        "0ab1a79e3ea410beb61786353568f1359e33eb39d86efbaffc39a2d18611b3d7"
    );
    let before: Value = serde_json::from_slice(V1_5).unwrap();
    let now: Value = serde_json::from_slice(V1_6).unwrap();
    assert_eq!(now["kind"], "github-vocabulary/v1.6");

    for list in ["actions", "kinds", "groups"] {
        let before_items = before[list].as_array().unwrap();
        let now_items = now[list].as_array().unwrap();
        for item in before_items {
            assert!(
                now_items.contains(item),
                "v1.5 {list} entry changed: {item}"
            );
        }
    }
    let added_actions: BTreeSet<&str> = now["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| !before["actions"].as_array().unwrap().contains(item))
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        added_actions,
        BTreeSet::from(["comment_delete", "review_comment_delete"]),
        "only the two comment deletion actions were added"
    );
    let added_kinds: BTreeSet<&str> = now["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| !before["kinds"].as_array().unwrap().contains(item))
        .map(|item| item["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        added_kinds,
        BTreeSet::from([
            "delete_issue_comment",
            "delete_review_comment",
            "github.collaborator_permission.get",
            "github.review_comment.get",
        ]),
        "only the two writes and two pre-reads were added as kinds"
    );
    let added_groups: Vec<Value> = now["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| !before["groups"].as_array().unwrap().contains(item))
        .cloned()
        .collect();
    assert_eq!(added_groups.len(), 1);
    assert_eq!(added_groups[0]["id"], "github.group.delete_comments");
    assert_eq!(
        added_groups[0]["members"],
        json!(["comment_delete", "review_comment_delete"])
    );

    let before_vocab = Vocabulary::load(V1_5).unwrap();
    let now_vocab = Vocabulary::load(V1_6).unwrap();
    assert_eq!(before_vocab.actions.len() + 2, now_vocab.actions.len());
    for (id, action) in &before_vocab.actions {
        let now_action = &now_vocab.actions[id];
        assert_eq!(
            now_action.definition_digest, action.definition_digest,
            "{id}"
        );
        assert_eq!(now_action.effect, action.effect, "{id}");
        assert_eq!(now_action.definition, action.definition, "{id}");
        assert_eq!(
            now_vocab.read_digest(id),
            before_vocab.read_digest(id),
            "{id} read digest"
        );
    }
    // Existing write requests and repository reads keep their exact digests.
    for vector in crate::gh_shim::plexus_contract_judge::load_vectors() {
        assert_eq!(
            now_vocab.write_digest(&vector.request),
            before_vocab.write_digest(&vector.request),
            "{}",
            vector.name
        );
    }
    for case in selection_cases() {
        assert_eq!(
            now_vocab.read_request_digest(&case["request"]),
            before_vocab.read_request_digest(&case["request"]),
            "{}",
            case["request"]
        );
    }
}

#[test]
fn v1_7_preserves_every_v1_6_action_kind_and_group() {
    let before: Value = serde_json::from_slice(V1_6).unwrap();
    let now = document();
    assert_eq!(now["kind"], "github-vocabulary/v1.7");
    for (list, added) in [("actions", 1), ("kinds", 3), ("groups", 1)] {
        let before_items = before[list].as_array().unwrap();
        let now_items = now[list].as_array().unwrap();
        assert_eq!(now_items.len(), before_items.len() + added, "{list}");
        for item in before_items {
            assert!(
                now_items.contains(item),
                "v1.6 {list} entry changed: {item}"
            );
        }
    }
    assert!(now["groups"].as_array().unwrap().iter().any(|group| {
        group["id"] == "github.group.label_issues" && group["members"] == json!(["issue_label"])
    }));
}

#[test]
fn an_action_offering_a_denied_kind_is_refused() {
    let mut offered = document();
    offered["actions"][0]["definition"] = json!(["github.denied.hooks"]);
    let id = offered["actions"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        load(offered).err(),
        Some(format!(
            "action {id} contains the denied kind github.denied.hooks"
        ))
    );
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
    let mut second = kind(&mut document, READ_OTHER).clone();
    second["kind"] = json!("github.repo.read_more");
    document["kinds"].as_array_mut().unwrap().push(second);
    assert_eq!(
        load(document).err().as_deref(),
        Some("kind github.repo.read_more is a second fallback")
    );
}
