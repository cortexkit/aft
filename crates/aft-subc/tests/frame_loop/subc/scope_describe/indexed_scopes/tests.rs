use super::*;

#[test]
fn scope_inventory_reuses_index_and_groups_only_matching_epochs() {
    let stamp = |name: &str, epoch| {
        serde_json::from_value::<ScopeStamp>(json!({
        "owner":{"kind":"direct"}, "ref": name, "scope_epoch":epoch, "kind":"head", "owner_authorized":true
    })).unwrap()
    };
    let empty = scope_watch::Inventory::default();
    let mut inventory = scope_watch::Inventory::default();
    inventory.add(
        scope_watch::Source::Shell,
        [stamp("a", 1), stamp("a", 2), stamp("b", 1)],
    );
    let mut indexed = IndexedScopes::default();
    indexed.refresh(&empty, &inventory);
    assert!(indexed.reconcile(&HashSet::new()));
    let mut keys = indexed
        .group(&("direct".into(), "a".into()))
        .map(|(key, _)| key.2)
        .collect::<Vec<_>>();
    keys.sort();
    assert_eq!(keys, [1, 2]);
    for _ in 0..10 {
        indexed.refresh(&inventory, &inventory);
        assert!(!indexed.reconcile(&HashSet::new()));
    }
    assert_eq!(indexed.rebuilds, 1);
    indexed.mark_dirty();
    indexed.reconcile(&HashSet::from([stamp_key(&stamp("a", 1))]));
    assert_eq!(indexed.group(&("direct".into(), "a".into())).count(), 1);
}
