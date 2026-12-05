
use super::*;

#[test]
fn undeclared_names_are_refused_when_loading_even_in_unused_branches() {
    for source in [
        "{% if false %}{{ undeclared }}{% endif %}",
        "{% if false %}{{ facts.harness.undeclared }}{% endif %}",
        "{% if tools.missing is defined %}unused{% endif %}",
    ] {
        let error = checked_set([("main", source)]).unwrap_err().to_string();
        assert!(
            error.contains("undeclared") || error.contains("missing"),
            "{error}"
        );
    }
    assert!(checked_set([("main", "ok"), ("unused", "{{ missing }}")]).is_err());
}

#[test]
fn plan_facts_and_catalog_spellings_are_distinct_render_inputs() {
    let plan = json!({
        "model": {"provider": "vendor", "id": "{{ verbatim }}\r\n"},
        "harness": {"id": "runner", "facts": ["shell"]},
        "tools": ["search"], "idle_start": []
    });
    let facts = serde_json::from_value(plan.clone()).unwrap();
    let rendered = render_facts(
        CatalogPreset::Head,
        Some(&facts),
        &|name| (name == "read").then(|| "read".into()),
        false,
        None,
    );
    assert_eq!(rendered["facts"], plan);
    assert_eq!(rendered["tools"]["search"], "");
    assert_eq!(rendered["tools"]["read"], "read");
    let set =
        checked_set([("main", "{{ preset }}:{{ facts.model.id }}:{{ tools.read }}")]).unwrap();
    assert_eq!(
        set.render("main", &rendered, RenderLimits::default())
            .unwrap()
            .text,
        "head:{{ verbatim }}\r\n:read"
    );
    assert!(
        render_facts(CatalogPreset::Reader, None, &|_| None, false, None)
            .get("facts")
            .is_none()
    );
}
