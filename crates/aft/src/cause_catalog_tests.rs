use cortexkit_causes::{compatible, CauseList};

fn current() -> CauseList {
    let list = crate::doctor::cause_list();
    list.check().unwrap();
    list
}

#[test]
fn cause_catalog_matches_the_repository_file() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../causes-aft.json");
    assert_eq!(current().to_json(), std::fs::read_to_string(path).unwrap());
}

#[test]
#[ignore = "uses the cause catalog read from the previous public release"]
fn cause_catalog_is_compatible_with_the_public_release() {
    let path = std::env::var_os("AFT_PREVIOUS_CAUSES")
        .expect("couldn't look: missing AFT_PREVIOUS_CAUSES");
    let bytes = std::fs::read(path).expect("couldn't look: unreadable public cause list");
    let previous: CauseList =
        serde_json::from_slice(&bytes).expect("couldn't look: malformed public cause list");
    previous
        .check()
        .expect("couldn't look: invalid public cause list");
    assert_eq!(
        previous.owner, "aft",
        "couldn't look: wrong public cause list owner"
    );
    let problems = compatible(&previous, &current());
    assert!(
        problems.is_empty(),
        "incompatible cause catalog: {problems:?}"
    );
}
