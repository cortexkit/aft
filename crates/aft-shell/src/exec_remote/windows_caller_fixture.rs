//! What ck-motor receives from and sends to a caller on Windows, as its owner
//! recorded it (see `fixtures/windows-caller/README.md`).

use serde_json::Value;

/// Every sample: name, `.json` text, `.jcs` bytes, `.sha256` text.
pub(crate) const SAMPLES: &[(&str, &str, &[u8], &str)] = &[
    (
        "run",
        include_str!("fixtures/windows-caller/run.json"),
        include_bytes!("fixtures/windows-caller/run.jcs"),
        include_str!("fixtures/windows-caller/run.sha256"),
    ),
    (
        "refused-network-folder",
        include_str!("fixtures/windows-caller/refused-network-folder.json"),
        include_bytes!("fixtures/windows-caller/refused-network-folder.jcs"),
        include_str!("fixtures/windows-caller/refused-network-folder.sha256"),
    ),
];

/// One sample, after checking its bytes against the recorded digest.
pub(crate) fn sample(name: &str) -> Value {
    use sha2::{Digest, Sha256};
    let (_, _, bytes, digest) = SAMPLES
        .iter()
        .find(|(sample, ..)| *sample == name)
        .unwrap_or_else(|| panic!("no recorded sample {name}"));
    assert_eq!(
        format!("{:x}", Sha256::digest(bytes)),
        digest.trim(),
        "{name}.jcs no longer matches its recorded digest"
    );
    serde_json::from_slice(bytes).unwrap()
}

/// The sample's records from `from_seq` on. An attach starts at a record it
/// names, and is sent no acceptance.
pub(crate) fn records(name: &str, from_seq: Option<u64>) -> Vec<Value> {
    let records = sample(name)["records"].as_array().unwrap().clone();
    records
        .into_iter()
        .filter(|record| match from_seq {
            None => true,
            Some(from) => {
                record["type"] != "accepted" && record["seq"].as_u64().is_none_or(|seq| seq >= from)
            }
        })
        .collect()
}

#[test]
fn recorded_samples_match_their_digests_and_decode_unchanged() {
    for (name, readable, _, _) in SAMPLES {
        let sample = sample(name);
        assert_eq!(
            serde_json::from_str::<Value>(readable).unwrap(),
            sample,
            "{name}: the readable form says something else"
        );
        for record in sample["records"].as_array().unwrap() {
            let decoded: super::types::StreamRecord =
                serde_json::from_value(record.clone()).unwrap();
            assert_eq!(&serde_json::to_value(&decoded).unwrap(), record, "{name}");
        }
        let request: super::types::RunRequest =
            serde_json::from_value(sample["request"].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            sample["request"],
            "{name}"
        );
    }
}
