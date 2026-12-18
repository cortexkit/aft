use super::*;

fn samples() -> Value {
    serde_json::from_str(include_str!(
        "../../../fixtures/sandbox-escape-desktop-v1/cases.json"
    ))
    .unwrap()
}

#[test]
fn sandbox_escape_replays_cingulate_desktop_answers() {
    let vectors = samples();
    let cases = vectors.as_object().unwrap();
    assert_eq!(cases.len(), 4);
    for (name, sample) in cases {
        let expected = match name.as_str() {
            "run-once-confirmed" => Settlement::Allow {
                scope: false,
                by_user: true,
            },
            "decline" => Settlement::Refused("sandbox_escape_declined".into()),
            // The daemon leaves the card pending if the confirmation fails.
            "run-once-declined" | "run-once-presence-unavailable" => Settlement::Pending,
            _ => panic!("unreviewed desktop answer vector: {name}"),
        };
        let record = &sample["requester_get"]["reply"]["body"]["result"];
        assert_eq!(escape::decode_record(record).unwrap(), expected, "{name}");
    }
}

#[test]
fn sandbox_escape_desktop_marker_does_not_override_an_explicit_nonuser() {
    let vectors = samples();
    let confirmed = &vectors["run-once-confirmed"]["requester_get"]["reply"]["body"]["result"];
    let declined = Settlement::Refused("sandbox_escape_declined".into());
    for answerer in [json!("head"), json!("automation"), Value::Null] {
        let mut record = confirmed.clone();
        record["answered_by"] = answerer;
        assert_eq!(escape::decode_record(&record).unwrap(), declined);
    }
    let mut record = confirmed.clone();
    record["answered_surface"] = json!("desktop");
    assert_eq!(escape::decode_record(&record).unwrap(), declined);
}
