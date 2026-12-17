//! Principal and harness trust matrix tests.

use super::*;

#[test]
fn trust_for_principal_matrix() {
    assert_eq!(
        trust_for_principal(&Some(Principal::Direct)),
        BindTrust::FirstParty
    );
    // Every first-party reserved id is asserted BY NAME, in one loop over
    // the full set, so two failure classes stay distinguishable: an empty
    // or broken allowlist reddens every name at once, while a dropped
    // single entry (the rename hazard) reddens exactly the missing name.
    // Both halves of each transitional rename pair stay listed until the
    // flip settles (see the allowlist comment).
    for module_id in ["llm-runner", "aft", "broca", "prefrontal"] {
        assert_eq!(
            trust_for_principal(&Some(Principal::Reserved {
                module_id: module_id.to_string(),
            })),
            BindTrust::FirstParty,
            "reserved module id '{module_id}' must resolve to first-party trust"
        );
    }
    assert_eq!(
        trust_for_principal(&Some(Principal::Reserved {
            module_id: "alfonso-core".to_string(),
        })),
        BindTrust::Untrusted
    );
    assert_eq!(
        trust_for_principal(&Some(Principal::Reserved {
            module_id: "subc-mcp".to_string(),
        })),
        BindTrust::Untrusted
    );
    for module_id in ["anything-unknown", "prefrontal-core"] {
        assert_eq!(
            trust_for_principal(&Some(Principal::Reserved {
                module_id: module_id.into()
            })),
            BindTrust::Untrusted
        );
    }
    assert_eq!(
        trust_for_principal(&Some(Principal::Unverified)),
        BindTrust::Untrusted
    );
    assert_eq!(trust_for_principal(&None), BindTrust::Untrusted);
}

#[test]
fn fed_harness_class_maps_to_untrusted_regardless_of_fingerprint_value() {
    let principal = Some(Principal::Direct);
    let fingerprint_a = "fed:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let fingerprint_b = "fed:0123456789abcdef111111111111111111111111111111111111111111111111";

    assert_eq!(
        trust_for_bind(fingerprint_a, &principal),
        BindTrust::Untrusted
    );
    assert_eq!(
        trust_for_bind(fingerprint_b, &principal),
        BindTrust::Untrusted
    );
}

/// The table above proves `trust_for_principal` maps correctly, and the
/// test above proves the `fed:` harness override wins — but neither
/// exercises the ordinary path, so an implementation that ignored the
/// principal entirely for non-fed harnesses would satisfy both. Pin the
/// delegation itself: on a normal harness the verdict must still come from
/// the principal, in both directions.
#[test]
fn trust_for_bind_delegates_to_the_principal_on_ordinary_harnesses() {
    for harness in ["opencode", "pi", "runner", "mcp:claude"] {
        assert_eq!(
            trust_for_bind(harness, &Some(Principal::Direct)),
            BindTrust::FirstParty,
            "a direct principal must stay first-party on {harness}"
        );
        assert_eq!(
            trust_for_bind(harness, &Some(Principal::Unverified)),
            BindTrust::Untrusted,
            "an unverified principal must stay untrusted on {harness}"
        );
        assert_eq!(
            trust_for_bind(harness, &None),
            BindTrust::Untrusted,
            "an absent principal must fail closed on {harness}"
        );
        assert_eq!(
            trust_for_bind(
                harness,
                &Some(Principal::Reserved {
                    module_id: "subc-mcp".to_string(),
                })
            ),
            BindTrust::Untrusted,
            "a non-allowlisted reserved module must stay untrusted on {harness}"
        );
    }
}

fn reserved(module_id: &str) -> Option<Principal> {
    Some(Principal::Reserved {
        module_id: module_id.to_string(),
    })
}

/// The harness module that hosts OpenCode must get exactly what the
/// direct OpenCode plugin gets. Every per-bind capability (structured
/// replies, bash observation, sandbox trust, host escalation, bash without
/// a permission ask) is decided from the `BindTrust` value alone, so the
/// test compares that value and each property derived from it, plus the
/// reply bytes, against a direct OpenCode bind.
#[test]
fn thalamus_harness_on_opencode_binds_like_the_direct_opencode_plugin() {
    let direct = trust_for_bind("opencode", &Some(Principal::Direct));
    let harness_module = trust_for_bind("opencode", &reserved("thalamus-harness"));
    assert_eq!(direct, BindTrust::FirstParty);
    assert_eq!(harness_module, BindTrust::FirstParty);
    assert_eq!(harness_module.label(), direct.label());
    assert_eq!(
        harness_module.allows_bash_observation(),
        direct.allows_bash_observation()
    );
    assert_eq!(harness_module.sandbox_trust(), direct.sandbox_trust());

    let result = ToolCallResult {
        text: "rendered text".to_string(),
        response: Response::success("req-1", json!({ "matches": 3 })),
    };
    let frame_for = |trust| {
        build_tool_response_frame(
            PROTOCOL_VERSION,
            route_key(1, 1),
            7,
            control_flags(),
            &result,
            trust,
        )
        .expect("tool response frame")
        .frame
        .body
    };
    let harness_body = frame_for(harness_module);
    assert_eq!(harness_body, frame_for(direct));
    let body: Value = serde_json::from_slice(&harness_body).unwrap();
    assert!(
        body.get("structuredContent").is_some(),
        "a first-party bind must receive the structured reply: {body}"
    );
}

#[test]
fn thalamus_harness_on_opencode2_is_first_party() {
    let principal = reserved("thalamus-harness");
    assert_eq!(
        trust_for_bind("opencode2", &principal),
        BindTrust::FirstParty
    );
    // The pair is per module: another reserved module on the same
    // harness name stays untrusted.
    assert_eq!(
        trust_for_bind("opencode2", &reserved("some-other-module")),
        BindTrust::Untrusted
    );
}

#[test]
fn thalamus_harness_on_claude_code_is_first_party_and_no_lookalike_is() {
    let principal = reserved("thalamus-harness");
    assert_eq!(
        trust_for_bind("claude-code", &principal),
        BindTrust::FirstParty
    );
    for harness in [
        "Claude-Code",
        "claude-code ",
        "claude",
        "claude_code",
        "fed:claude-code",
    ] {
        assert_eq!(
            trust_for_bind(harness, &principal),
            BindTrust::Untrusted,
            "thalamus-harness must stay untrusted on harness {harness:?}"
        );
    }
    // Another reserved module binding for Claude Code stays untrusted.
    for module in ["thalamus-pi", "some-other-module"] {
        assert_eq!(
            trust_for_bind("claude-code", &reserved(module)),
            BindTrust::Untrusted,
            "{module} must stay untrusted on claude-code"
        );
    }
}

#[test]
fn thalamus_harness_on_antigravity_is_first_party_and_no_lookalike_is() {
    let principal = reserved("thalamus-harness");
    assert_eq!(
        trust_for_bind("antigravity", &principal),
        BindTrust::FirstParty
    );
    for harness in [
        "Antigravity",
        "antigravity ",
        " antigravity",
        "anti-gravity",
        "fed:antigravity",
    ] {
        assert_eq!(
            trust_for_bind(harness, &principal),
            BindTrust::Untrusted,
            "thalamus-harness must stay untrusted on harness {harness:?}"
        );
    }
    for module in ["thalamus-pi", "some-other-module"] {
        assert_eq!(
            trust_for_bind("antigravity", &reserved(module)),
            BindTrust::Untrusted,
            "{module} must stay untrusted on antigravity"
        );
    }
}

#[test]
fn thalamus_pi_on_pi_is_first_party_and_nowhere_else() {
    let principal = reserved("thalamus-pi");
    assert_eq!(trust_for_bind("pi", &principal), BindTrust::FirstParty);
    for harness in ["opencode", "opencode2", "runner", "Pi", "pi ", "fed:pi", ""] {
        assert_eq!(
            trust_for_bind(harness, &principal),
            BindTrust::Untrusted,
            "thalamus-pi must stay untrusted on harness {harness:?}"
        );
    }
    // Another reserved module binding for Pi stays untrusted.
    assert_eq!(
        trust_for_bind("pi", &reserved("some-other-module")),
        BindTrust::Untrusted
    );
    assert_eq!(trust_for_principal(&principal), BindTrust::Untrusted);
}

/// Pi heads moving into `thalamus-harness` keep first-party trust under
/// the new module, beside the old `thalamus-pi` pair; only the exact
/// harness name `pi` counts.
#[test]
fn thalamus_harness_on_pi_is_first_party_and_no_lookalike_is() {
    let principal = reserved("thalamus-harness");
    assert_eq!(trust_for_bind("pi", &principal), BindTrust::FirstParty);
    for harness in ["Pi", "pi ", " pi", "pi2", "fed:pi"] {
        assert_eq!(
            trust_for_bind(harness, &principal),
            BindTrust::Untrusted,
            "thalamus-harness must stay untrusted on harness {harness:?}"
        );
    }
    // The old pair still holds until the move is complete.
    assert_eq!(
        trust_for_bind("pi", &reserved("thalamus-pi")),
        BindTrust::FirstParty
    );
}

/// Trust for the harness module is per harness: the same principal
/// binding for any harness it does not host must stay untrusted.
#[test]
fn thalamus_harness_stays_untrusted_on_other_harnesses() {
    let principal = reserved("thalamus-harness");
    for harness in [
        "runner",
        "mcp:claude",
        "OpenCode",
        "opencode ",
        "opencode2 ",
        "",
    ] {
        assert_eq!(
            trust_for_bind(harness, &principal),
            BindTrust::Untrusted,
            "thalamus-harness must stay untrusted on harness {harness:?}"
        );
    }
    // The principal alone, with no harness, never confers trust.
    assert_eq!(trust_for_principal(&principal), BindTrust::Untrusted);
    // The fed: override still wins over the harness-scoped pair.
    assert_eq!(
        trust_for_bind("fed:opencode", &principal),
        BindTrust::Untrusted
    );
}

/// The module id match is exact: look-alike ids on OpenCode gain nothing.
#[test]
fn look_alike_harness_module_ids_stay_untrusted_on_opencode() {
    for module_id in [
        "thalamus-harnesses",
        "thalamus",
        "thalamus-harness ",
        "Thalamus-Harness",
        "ck-thalamus-harness",
        "opencode",
    ] {
        assert_eq!(
            trust_for_bind("opencode", &reserved(module_id)),
            BindTrust::Untrusted,
            "reserved module id {module_id:?} must stay untrusted on opencode"
        );
    }
}

/// Adding a harness-scoped pair must not change any existing first-party
/// principal: each one stays first-party on every ordinary harness.
#[test]
fn existing_first_party_principals_are_unchanged_by_harness_scoped_modules() {
    for harness in ["opencode", "pi", "runner", "mcp:claude"] {
        assert_eq!(
            trust_for_bind(harness, &Some(Principal::Direct)),
            BindTrust::FirstParty,
            "direct must stay first-party on {harness}"
        );
        for module_id in ["llm-runner", "aft", "broca", "prefrontal"] {
            assert_eq!(
                trust_for_bind(harness, &reserved(module_id)),
                BindTrust::FirstParty,
                "reserved module id {module_id:?} must stay first-party on {harness}"
            );
        }
        for module_id in ["alfonso-core", "prefrontal-core", "anything-unknown"] {
            assert_eq!(
                trust_for_bind(harness, &reserved(module_id)),
                BindTrust::Untrusted
            );
        }
    }
}
