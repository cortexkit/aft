use super::*;

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Reply(Option<Answer>),
    Cancellation(Cancel),
}

#[test]
fn recorded_worker_escape_replies_decode_to_the_expected_outcomes() {
    use Outcome::{Cancellation, Reply};

    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo package directory");
    let vectors = Path::new(&manifest_dir).join("../../test-vectors/worker-escape-v1");
    let ran = || Answer::Ran("Published prefrontal-core 0.4.0.".into());
    let declined = || Answer::Declined(Some("Publish from the release checklist instead.".into()));
    let pending = || Answer::Pending(RequestId("esc_0000000000000001".into()));
    let forward = || Reply(Some(Answer::Forward));

    let mut checked = 0;
    for file in std::fs::read_dir(vectors).unwrap() {
        let path = file.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap();
        let sample: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(sample["route"]["principal"], "reserved:aft", "{name}");
        assert_eq!(sample["route"]["scope_kind"], "worker", "{name}");
        assert_eq!(sample["route"]["surface"], "management", "{name}");

        let reply = match sample["frame"].as_str().unwrap() {
            "response" => Ok(sample["reply"].clone()),
            "error" => {
                let body: subc_protocol::ErrorBody =
                    serde_json::from_value(sample["reply"].clone()).unwrap();
                Err(WireFailure::Refused(body.code))
            }
            frame => panic!("{name}: unexpected frame {frame}"),
        };
        let request = &sample["request"];
        let outcome = match request["method"].as_str().unwrap() {
            REQUEST => Reply(decode_request(reply)),
            WAIT => {
                let id = RequestId(request["params"]["request_id"].as_str().unwrap().into());
                Reply(decode_wait(reply, &id))
            }
            CANCEL => Cancellation(decode_cancel(reply)),
            method => panic!("{name}: unexpected method {method}"),
        };
        let expected = match name {
            "request-pending.json" | "wait-pending.json" => Reply(Some(pending())),
            "request-forward.json"
            | "wait-forward.json"
            | "wait-head-gone.json"
            | "invalid-shell.json" => forward(),
            "request-withdrawn.json" => Reply(Some(Answer::Tombstoned)),
            "wait-ran.json" => Reply(Some(ran())),
            "wait-declined.json" => Reply(Some(declined())),
            "cancel-pending.json"
            | "cancel-again.json"
            | "cancel-unknown.json"
            | "cancel-key-pending.json"
            | "cancel-key-unseen.json" => Cancellation(Cancel::Cancelled),
            "cancel-key-both-fields.json" => Cancellation(Cancel::Unconfirmed),
            "cancel-after-ran.json" => Cancellation(Cancel::Answered(ran())),
            "cancel-after-declined.json" | "cancel-key-after-declined.json" => {
                Cancellation(Cancel::Answered(declined()))
            }
            "cancel-after-forward.json" => Cancellation(Cancel::Answered(Answer::Forward)),
            _ => panic!("{name}: no expected outcome for this wire capture"),
        };
        assert_eq!(outcome, expected, "{name}");
        checked += 1;
    }
    assert_eq!(checked, 19);
}
