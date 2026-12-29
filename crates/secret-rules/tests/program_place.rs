use std::collections::BTreeMap;

use secret_rules::program_place::{program_place, Platform, ProgramFacts, Refused, HEAD_BYTES};
use serde::Deserialize;

#[derive(Deserialize)]
struct Vectors {
    groups: BTreeMap<String, Vec<Case>>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    facts: Facts,
    expect: String,
    why: String,
}

#[derive(Deserialize)]
struct Facts {
    platform: String,
    chosen: String,
    resolved: String,
    regular_file: bool,
    executable: bool,
    raises_rights: bool,
    head: String,
}

#[test]
fn program_place_vectors() {
    let vectors: Vectors = serde_json::from_str(include_str!("../vectors/program_place.json"))
        .expect("parse program place vectors");
    for (group, cases) in vectors.groups {
        for case in cases {
            let facts = case.facts;
            let platform = match facts.platform.as_str() {
                "macos" => Platform::MacOs,
                "linux" => Platform::Linux,
                "windows" => Platform::Windows,
                other => panic!("unknown platform {other:?}"),
            };
            assert_eq!(facts.platform, group, "{}", case.name);
            let head = decode_hex(&facts.head);
            assert!(head.len() <= HEAD_BYTES, "{}", case.name);
            let result = program_place(&ProgramFacts {
                platform,
                chosen: &facts.chosen,
                resolved: &facts.resolved,
                regular_file: facts.regular_file,
                executable: facts.executable,
                raises_rights: facts.raises_rights,
                head: &head,
            });
            let code = result.err().map_or("allowed", Refused::code);
            assert_eq!(code, case.expect, "{}: {}", case.name, case.why);
            assert_eq!(result.err(), Refused::from_code(&case.expect));
        }
    }
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(
        hex.is_ascii() && hex.len().is_multiple_of(2),
        "invalid hex: {hex}"
    );
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex byte"))
        .collect()
}
