use super::*;

fn sample(body: &str) -> CatalogEntry {
    let mut body: serde_json::Value = serde_json::from_str(body).unwrap();
    serde_json::from_value(body["modules"][0].take()).unwrap()
}

const RUNNING: &str =
    include_str!("../../../fixtures/catalog-state-v1/catalog-list.running.reply.json");
const ACCEPTING: &str =
    include_str!("../../../fixtures/catalog-state-v1/catalog-list.accepting.reply.json");
const WARMING: &str =
    include_str!("../../../fixtures/catalog-state-v1/catalog-list.warming.reply.json");
const REPLACED: &str =
    include_str!("../../../fixtures/catalog-state-v1/catalog-list.replaced.reply.json");

#[test]
fn catalog_state_carries_last_running_discovery_through_both_drain_phases() {
    let mut presence = CatalogPresence::default();
    let mut running = sample(RUNNING);
    // The sample module is not first party. Exercise a verified registration too.
    running.nonce_verified = true;
    running.first_party = Some(true);
    presence.update(&mut [running.clone()]);

    for (body, state) in [
        (ACCEPTING, CatalogState::Restarting),
        (WARMING, CatalogState::Restarting),
        (WARMING, CatalogState::Starting),
    ] {
        let mut entry = sample(body);
        entry.state = Some(state.clone());
        assert!(advertises(&entry, "accepting-drain/v1"));
        // A missing projection must not replace the last running declaration.
        entry.capabilities = None;
        assert!(entry.first_party.is_none());
        assert!(!entry.nonce_verified);
        presence.update(std::slice::from_mut(&mut entry));
        assert_eq!(entry.state, Some(state));
        assert!(!entry.ready);
        assert!(advertises(&entry, "accepting-drain/v1"));
        assert_eq!(entry.first_party, Some(true));
        assert!(entry.nonce_verified);
        assert_eq!(entry.origin, running.origin);
        assert_eq!(entry.incarnation, running.incarnation);
        assert_eq!(
            entry.approved_declarations_digest,
            running.approved_declarations_digest
        );
        assert_eq!(
            entry.requested_declarations_digest,
            running.requested_declarations_digest
        );
    }

    let mut replaced = sample(REPLACED);
    assert_ne!(replaced.module_version, running.module_version);
    presence.update(std::slice::from_mut(&mut replaced));
    assert_eq!(replaced, sample(REPLACED));
    let mut restarting = sample(WARMING);
    restarting
        .module_version
        .clone_from(&replaced.module_version);
    presence.update(std::slice::from_mut(&mut restarting));
    assert_eq!(restarting.first_party, replaced.first_party);
    assert!(!restarting.nonce_verified);
}

#[test]
fn catalog_state_does_not_keep_marks_after_terminal_absent_or_replacement_entries() {
    for state in [
        None,
        Some(CatalogState::Stopped),
        Some(CatalogState::Disabled),
        Some(CatalogState::Failed),
        Some(CatalogState::Unknown("paused".into())),
    ] {
        let mut presence = CatalogPresence::default();
        presence.update(&mut [sample(RUNNING)]);
        presence.update(&mut [sample(ACCEPTING)]);
        if let Some(state) = state {
            let mut terminal = sample(WARMING);
            terminal.state = Some(state);
            assert!(!is_present(&terminal));
            assert!(!advertises(&terminal, "accepting-drain/v1"));
            presence.update(&mut [terminal]);
        } else {
            presence.update(&mut []);
        }
        let mut drain = sample(WARMING);
        presence.update(std::slice::from_mut(&mut drain));
        assert_eq!(drain, sample(WARMING));
    }

    let mut presence = CatalogPresence::default();
    let mut drain = sample(WARMING);
    presence.update(std::slice::from_mut(&mut drain));
    assert_eq!(drain, sample(WARMING), "first seen draining has no marks");

    presence.update(&mut [sample(RUNNING)]);
    drain.incarnation = Some("replacement".into());
    presence.update(std::slice::from_mut(&mut drain));
    assert_eq!(drain, sample(WARMING));
    presence.update(std::slice::from_mut(&mut drain));
    assert_eq!(drain, sample(WARMING), "replacement cleared the old marks");
}
