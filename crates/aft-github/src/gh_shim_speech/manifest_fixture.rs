pub(super) fn fixture_manifest() -> Manifest {
    on_this_system(
        serde_json::from_str(include_str!("fixtures/initial-manifest-v1.json"))
            .expect("initial manifest fixture"),
    )
}

/// The list with the system the test runs on added to each row. The fixtures
/// name macOS and Linux; the reads of workers exist nowhere else.
pub(super) fn on_this_system(manifest: Manifest) -> Manifest {
    fn add(rows: &mut Value) {
        for row in rows.as_array_mut().into_iter().flatten() {
            let Some(platforms) = row.get_mut("platform").and_then(Value::as_array_mut) else {
                continue;
            };
            if !platforms.iter().any(|name| name == current_platform()) {
                platforms.push(current_platform().into());
            }
        }
    }
    let mut list = serde_json::to_value(manifest).expect("manifest is JSON");
    let tiers = list["tiers"].as_object_mut().into_iter().flatten();
    tiers.for_each(|(_, rows)| add(rows));
    add(&mut list["api_rules"]);
    serde_json::from_value(list).expect("manifest is unchanged otherwise")
}

/// Save the owners a fixture names as the live ones, in the daemon's memory and
/// in the file of the shells. The commands in force stay those of AFT's own
/// list, whatever the fixture declares.
#[allow(dead_code)] // Not every module that includes this file connects bots.
pub(super) fn connect_bots(paths: &StatePaths, manifest: &Manifest) {
    connect(paths, &manifest.bindings);
}

/// Service Connections decides, and no repository has a bot.
#[allow(dead_code)]
pub(super) fn connect_no_bot(paths: &StatePaths) {
    connect(paths, &BTreeMap::new());
}

#[allow(dead_code)]
fn connect(paths: &StatePaths, bots: &BTreeMap<String, String>) {
    live_owners::decide_for_test(
        &paths.root,
        Some(&json!({"format_version": 1, "generation": 1, "repositories": bots})),
    );
}

/// Save a checked route as one that was checked under the owners in force.
/// Records of other owners don't count.
#[allow(dead_code)]
pub(super) fn write_rung_under_owners(paths: &StatePaths, record: &RungRecord) {
    let mut record = record.clone();
    record.owners = live_owners::view(paths).fingerprint();
    write_rung_record_silently(paths, &record);
}
