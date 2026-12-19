//! Which lane an outline or zoom call runs on: only a call whose every target
//! is an http(s) URL reads nothing in the root and goes to `Lane::UrlFetch`.

use serde_json::json;

use super::*;

fn lane_of(name: &str, arguments: Value) -> Lane {
    lane_for(name, &arguments, || {
        panic!("outline and zoom never look up the actor to pick a lane")
    })
}

#[test]
fn outline_and_zoom_of_only_urls_take_the_url_fetch_lane() {
    for (name, arguments) in [
        ("outline", json!({ "target": "https://example.test/docs" })),
        (
            "outline",
            json!({ "target": ["https://a.example/x", "http://b.example/y"] }),
        ),
        (
            "zoom",
            json!({ "batch": [{ "target": "https://a.example/x", "symbols": "Intro" }] }),
        ),
        (
            "zoom",
            json!({ "batch": [
                { "target": "https://a.example/x", "symbols": "Intro" },
                { "target": "http://b.example/y", "symbols": ["A", "B"] },
            ] }),
        ),
        // Older argument names the translator still accepts.
        (
            "zoom",
            json!({ "url": "https://a.example/x", "symbols": "Intro" }),
        ),
        (
            "zoom",
            json!({ "targets": [{ "path": "https://a.example/x", "url": "https://a.example/x" }] }),
        ),
    ] {
        assert_eq!(
            lane_of(name, arguments.clone()),
            Lane::UrlFetch,
            "{name} {arguments}"
        );
    }
}

#[test]
fn outline_and_zoom_naming_anything_but_urls_stay_on_the_read_lane() {
    for (name, arguments) in [
        ("outline", json!({ "target": "src/main.rs" })),
        ("outline", json!({ "target": "src" })),
        (
            "outline",
            json!({ "target": ["https://a.example/x", "src/main.rs"] }),
        ),
        ("outline", json!({ "target": [] })),
        ("outline", json!({})),
        ("outline", json!({ "target": 7 })),
        (
            "zoom",
            json!({ "batch": [{ "target": "issue://42", "symbols": "body" }] }),
        ),
        (
            "zoom",
            json!({ "batch": [{ "target": "pr://7", "symbols": "body" }] }),
        ),
        (
            "zoom",
            json!({ "batch": [
                { "target": "https://a.example/x", "symbols": "Intro" },
                { "target": "src/lib.rs", "symbols": "run" },
            ] }),
        ),
        ("zoom", json!({ "batch": [] })),
        ("zoom", json!({ "batch": "https://a.example/x" })),
        ("zoom", json!({ "batch": ["https://a.example/x"] })),
        (
            "zoom",
            json!({ "url": "https://a.example/x", "targets": [{ "file": "src/lib.rs" }] }),
        ),
    ] {
        assert_eq!(
            lane_of(name, arguments.clone()),
            Lane::PureRead,
            "{name} {arguments}"
        );
    }
}

#[test]
fn other_tools_naming_a_url_keep_their_lane() {
    assert_eq!(
        lane_of("read", json!({ "file": "https://a.example/x" })),
        Lane::PureRead
    );
    assert_eq!(
        lane_of("edit", json!({ "file": "https://a.example/x" })),
        Lane::Mutating
    );
}
