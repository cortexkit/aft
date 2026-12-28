use super::*;
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use crate::subc::{consent, ConsentFuture};
use serde_json::Map;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use subc_protocol::scope::{ScopeSelector, ScopeStamp};

static RECORDINGS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../../test-vectors/card-words-v1/cards.json"
    ))
    .unwrap()
});

const ENGLISH: &str = include_str!("../../../../../test-vectors/aft-card-words-v1/en.ftl");
// Request extension size accepted by the card-words/v1 decoder.
const MAX_CARD_WORDS_BYTES: usize = 262_144;

pub(crate) fn check_text(english: &Value, words: &Value) {
    check_text_with_english(english, words, ENGLISH);
}

pub(crate) fn check_text_with_english(english: &Value, words: &Value, catalog: &str) {
    if english.as_str().is_none_or(str::is_empty) {
        assert!(words.is_null(), "extra words for {english}: {words}");
        return;
    }
    let text = Text::from_json(words).unwrap();
    if text == Text::AsWritten {
        return;
    }
    let Text::Phrase(phrase) = text else {
        panic!("expected a phrase: {words}");
    };
    assert!(phrase.module.is_none(), "AFT owns this phrase: {words}");
    let list = cortexkit_causes::CauseList::new("aft").with_phrases(definitions());
    list.allows_phrase(&phrase).unwrap();
    let mut pattern = catalog
        .lines()
        .filter_map(|line| line.split_once(" = "))
        .find_map(|(id, pattern)| (id == phrase.code).then_some(pattern))
        .unwrap_or_else(|| panic!("no English for {}", phrase.code));
    let mut english_from_phrase = String::new();
    let mut used = 0;
    while let Some((before, after)) = pattern.split_once("{ $") {
        english_from_phrase.push_str(before);
        let (name, rest) = after.split_once(" }").unwrap();
        match &phrase.values[name] {
            cortexkit_causes::Value::String(text) => english_from_phrase.push_str(text),
            cortexkit_causes::Value::Integer(count) => {
                english_from_phrase.push_str(&count.to_string())
            }
            cortexkit_causes::Value::Thing {
                name: Some(name), ..
            } => english_from_phrase.push_str(name),
            cortexkit_causes::Value::Names { names, total } => {
                assert_eq!(*total, names.len() as u64, "a row must list all its names");
                for (i, name) in names.iter().enumerate() {
                    if i > 0 {
                        let separator = if i + 1 == names.len() { " and " } else { ", " };
                        english_from_phrase.push_str(separator);
                    }
                    english_from_phrase.push_str(name);
                }
            }
            value => panic!("unsupported sample value {value:?}"),
        }
        pattern = rest;
        used += 1;
    }
    english_from_phrase.push_str(pattern);
    assert_eq!(used, phrase.values.len(), "unused values: {words}");
    assert_eq!(
        english.as_str(),
        Some(english_from_phrase.as_str()),
        "{words}"
    );
}

/// Keep the same coverage rules for the recorded consent and AFT's cards.
fn consent_texts(params: &Value, check: impl Fn(&Value, &Value)) {
    let words = &params["words"];
    let map = words.as_object().unwrap();
    let mut remaining = map.keys().map(String::as_str).collect::<Vec<_>>();
    let mut take = |field: &str| remaining.retain(|key| *key != field);
    for field in ["title", "prompt"] {
        check(&params[field], &words[field]);
        take(field);
    }
    check_labels(&params["target"], &words["target"], &["label"], &check);
    take("target");
    if let Some(facts) = params["facts"].as_array() {
        let wording = words["facts"].as_array().unwrap();
        assert_eq!(wording.len(), facts.len());
        for (fact, words) in facts.iter().zip(wording) {
            check_labels(fact, words, &["label", "value"], &check);
        }
        take("facts");
    }
    for field in ["options", "inputs"] {
        if let Some(items) = params[field].as_array() {
            let keyed = words[field].as_object().unwrap();
            assert_eq!(items.len(), keyed.len());
            for item in items {
                check_labels(
                    item,
                    &keyed[item["id"].as_str().unwrap()],
                    &["label"],
                    &check,
                );
            }
            take(field);
        }
    }
    assert!(remaining.is_empty(), "extra words: {remaining:?}");
}

fn check_labels(english: &Value, words: &Value, fields: &[&str], check: &impl Fn(&Value, &Value)) {
    for field in fields {
        check(&english[field], &words[field]);
    }
    if let Some(words) = words.as_object() {
        assert!(words.keys().all(|key| fields.contains(&key.as_str())));
    } else {
        assert!(words.is_null());
    }
}

pub(crate) fn check_consent(params: &Value) {
    consent_texts(params, check_text);
    assert!(params["words"].to_string().len() <= MAX_CARD_WORDS_BYTES);
}

#[test]
fn card_words_recorded_password_filing_uses_the_same_coverage_rules() {
    let recorded = &RECORDINGS["password-file"]["request"]["params"];
    consent_texts(recorded, |english, words| {
        if words == "as_written" {
            assert_eq!(english, "Terminal");
            return;
        }
        Text::from_json(words).unwrap();
        let expected = match words["code"].as_str().unwrap() {
            "sudo_password" => "Sudo password",
            "allow_once" => "Allow once",
            "not_now" => "Not now",
            "password_opens_for_this_command" => "The password opens only for this command.",
            "enter_one_use_password" => "Enter a one-use password",
            id => panic!("unexpected phrase {id}"),
        };
        assert_eq!(english, expected);
    });
}

fn file_permission(reason: &str) -> Value {
    let path = "/example/orchard/apple.txt";
    consent::request_params(
        "persisted-key",
        "read",
        "read",
        path,
        reason,
        "example",
        path,
        None,
    )
}

fn same_fields(a: &Map<String, Value>, b: &Map<String, Value>) {
    assert_eq!(a.len(), b.len());
    assert!(
        a.keys().all(|key| b.contains_key(key)),
        "{a:?} differs from {b:?}"
    );
}

#[test]
fn card_words_permission_filings_round_trip_in_english() {
    let mut samples = Map::new();
    for (operation, grant_kind) in [AccessOperation::Read, AccessOperation::Write]
        .into_iter()
        .flat_map(|op| [GrantKind::File, GrantKind::Subtree].map(|kind| (op, kind)))
    {
        let path = PathBuf::from(if grant_kind == GrantKind::File {
            "/example/orchard/apple.txt"
        } else {
            "/example/orchard"
        });
        let grant = AccessGrant {
            operation,
            kind: grant_kind,
            path,
        };
        let operation = if operation == AccessOperation::Read {
            "read"
        } else {
            "write"
        };
        // The shared recording uses POSIX paths even when tested on Windows.
        let pattern = consent::pattern(&grant).replace('\\', "/");
        let mut params = consent::request_params(
            "persisted-key",
            operation,
            operation,
            grant.path.to_str().unwrap(),
            &consent::scope_reason(&grant),
            "example",
            &pattern,
            None,
        );
        assert_eq!(
            params["pattern"] == params["paths"][0],
            grant_kind == GrantKind::File
        );
        describe_permission(&mut params);
        let recorded = &RECORDINGS["folder-file"]["request"]["params"];
        same_fields(params.as_object().unwrap(), recorded.as_object().unwrap());
        same_fields(
            params["words"].as_object().unwrap(),
            recorded["words"].as_object().unwrap(),
        );
        check_text(&params["reason"], &params["words"]["reason"]);
        check_access_size(&params);
        let kind = if grant_kind == GrantKind::File {
            "file"
        } else {
            "tree"
        };
        samples.insert(format!("{operation}-{kind}"), params);
    }
    let mut shell = consent::request_params(
        "persisted-key",
        "bash",
        "exec",
        "/example/orchard",
        SHELL.literal(),
        "example",
        "ls",
        None,
    );
    shell["command"] = json!("ls");
    describe_permission(&mut shell);
    same_fields(
        shell.as_object().unwrap(),
        RECORDINGS["command-file"]["request"]["params"]
            .as_object()
            .unwrap(),
    );
    check_text(&shell["reason"], &shell["words"]["reason"]);
    check_access_size(&shell);
    samples.insert("shell".into(), shell);

    let macos = consent::macos_card("/example/orchard", "Cedar Sync");
    let recorded = &RECORDINGS["macos-file"]["request"]["params"];
    same_fields(macos.as_object().unwrap(), recorded.as_object().unwrap());
    same_fields(
        macos["words"].as_object().unwrap(),
        recorded["words"].as_object().unwrap(),
    );
    check_text(&macos["steps"], &macos["words"]["steps"]);
    check_access_size(&macos);
    samples.insert("macos".into(), macos);
    assert!(consent::macos_card("/example/orchard", &"é".repeat(401))
        .get("words")
        .is_none());

    let mut samples = Value::Object(samples);
    samples.sort_all_objects();
    let sample_json = serde_json::to_string_pretty(&samples).unwrap() + "\n";
    let fixture = crate::test_support::manifest_dir()
        .join("../../test-vectors/aft-card-words-v1/access.json");
    if std::env::var_os("AFT_UPDATE_ACCESS_CARD_WORDS").is_some() {
        std::fs::write(&fixture, &sample_json).unwrap();
    }
    assert_eq!(std::fs::read_to_string(fixture).unwrap(), sample_json);
}

fn check_access_size(params: &Value) {
    let mut legacy = params.clone();
    let words = legacy.as_object_mut().unwrap().remove("words").unwrap();
    cingulate_decode::AccessRequest::decode(legacy).unwrap();
    assert!(words.to_string().len() <= MAX_CARD_WORDS_BYTES);
}

#[test]
fn card_words_counted_hour_button_still_renders_an_old_record() {
    check_text(
        &json!("Allow for 1 hour"),
        &json!({"code":"local_secret_allow_hours", "values":{"hours":1}}),
    );
}

fn entry(id: &str, provides: Option<&[&str]>) -> CatalogEntry {
    let mut entry = json!({"module_id": id, "roles": [], "control_ops": []});
    if let Some(provides) = provides {
        entry["capabilities"] =
            json!({"provides": provides, "requires": [], "must_never_reach": []});
    }
    serde_json::from_value(entry).unwrap()
}

#[test]
fn card_words_requires_an_explicit_approvals_advertisement() {
    assert!(!advertised(&[]));
    assert!(!advertised(&[
        entry("other", Some(&[CAPABILITY])),
        entry("cingulate", None)
    ]));
    assert!(!advertised(&[entry("cingulate", Some(&["card-words/v2"]))]));
    assert!(advertised(&[entry("cingulate", Some(&[CAPABILITY]))]));
}

struct Recorder {
    enabled: bool,
    calls: Mutex<Vec<ConsentCall>>,
    error: Option<ConsentError>,
}

impl ConsentTransport for Recorder {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        let worded = call.params.get("words").is_some();
        self.calls.lock().unwrap().push(call);
        let error = self.error.clone().filter(|_| worded);
        Box::pin(async move { error.map_or(Ok(json!({"elicitation_id":"acc_1"})), Err) })
    }

    fn supports_card_words(&self, _: Duration) -> consent::presence::CapabilityFuture {
        let enabled = self.enabled;
        Box::pin(async move { enabled })
    }

    fn supports_card_presence(&self, _: Duration) -> consent::presence::CapabilityFuture {
        Box::pin(async { true })
    }
}

fn call(params: Value) -> ConsentCall {
    let scope: ScopeStamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"worker","ref":"fake-agent","scope_epoch":7,"owner_authorized":true})).unwrap();
    ConsentCall::new(
        ScopeSelector::new(scope.owner, scope.scope_ref, Some(scope.scope_epoch)),
        "/example/orchard".into(),
        "test".into(),
        "consent.request",
        params,
        Duration::from_secs(2),
    )
}

#[tokio::test]
async fn card_words_replays_legacy_filing_without_changing_its_key_or_presence() {
    // The durable request can have been written before AFT knew about words.
    let mut params = file_permission("Covers reading this file only.");
    params["require_presence"] = json!(true);
    let recorded = serde_json::to_string(&params).unwrap();
    let refused = &RECORDINGS["refused-missing-reason"]["reply"]["error"];
    let refusal = ConsentError::Refused {
        code: refused["code"].as_str().unwrap().into(),
        message: refused["message"].as_str().unwrap().into(),
    };
    for (enabled, error, count, ok) in [
        (false, None, 1, true),
        (true, None, 1, true),
        (true, Some(refusal), 2, true),
        (
            true,
            Some(ConsentError::Unavailable("reply lost".into())),
            1,
            false,
        ),
        (
            true,
            Some(ConsentError::Refused {
                code: "access_unavailable".into(),
                message: "not admitted".into(),
            }),
            1,
            false,
        ),
    ] {
        let reloaded = serde_json::from_str(&recorded).unwrap();
        let transport = Recorder {
            enabled,
            error: error.clone(),
            calls: Mutex::new(Vec::new()),
        };
        let result = consent::presence::file(&transport, call(reloaded)).await;
        assert_eq!(
            result,
            if ok {
                Ok("acc_1".into())
            } else {
                Err(error.unwrap())
            }
        );
        let calls = transport.calls.into_inner().unwrap();
        assert_eq!(calls.len(), count);
        for (i, request) in calls.into_iter().enumerate() {
            let mut params = request.params;
            let words = params.as_object_mut().unwrap().remove("words");
            assert_eq!(words.is_some(), enabled && i == 0);
            if let Some(words) = words {
                check_text(&params["reason"], &words["reason"]);
            }
            assert_eq!(serde_json::to_string(&params).unwrap(), recorded);
        }
    }
}

#[tokio::test]
async fn card_words_uncovered_and_unsupported_cards_stay_english() {
    let mut uncovered = file_permission(READ_FILE.literal());
    uncovered["no_answer"] = json!("Skip the report.");
    describe_permission(&mut uncovered);
    assert!(uncovered.get("words").is_none());
    let transport = Recorder {
        enabled: true,
        error: None,
        calls: Mutex::new(Vec::new()),
    };
    let params = RECORDINGS["sandbox-file"]["request"]["params"].clone();
    assert!(params.get("words").is_none());
    file(&transport, call(params.clone()), |call| {
        transport.call(call)
    })
    .await
    .unwrap();
    assert_eq!(transport.calls.into_inner().unwrap()[0].params, params);
}
