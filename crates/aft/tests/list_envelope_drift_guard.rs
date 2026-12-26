use crate::list_cut_guard::{discover_list_cutting_sites, validate_discovered_cuts, DiscoveredCut};

#[test]
fn registry_free_discovery_test_every_site_resolves() {
    let discovered = discover_list_cutting_sites();
    assert!(!discovered.is_empty(), "discovery must find list cuts");
    let errors = validate_discovered_cuts(&discovered);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn mutation_unregistered_take_in_grep_reds() {
    let site = DiscoveredCut {
        crate_name: "aft-tools",
        file: "commands/grep.rs".to_string(),
        line: 500,
        enclosing_item: "new_unregistered_fn".to_string(),
        primitive: ".take(",
        snippet: "items.iter().take(3);".to_string(),
    };
    let error = crate::list_cut_guard::resolve_cut(&site).unwrap_err();
    assert!(
        error.contains("unregistered list-cutting site at commands/grep.rs:500"),
        "{error}"
    );
    assert!(error.contains("in item 'new_unregistered_fn'"), "{error}");
}
