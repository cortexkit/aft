//! The vault's recorded answers for keys with a port or an IP address, read by
//! the client that talks to the real vault.

use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;
use crate::secret::{
    ApiKeyTarget, NotFoundReason, SecretScope, SecretUseTransport, SecretVault, SubcSecretVault,
    UseAnswer,
};

const TARGETS: &str = include_str!("../../tests/fixtures/secret_rule_port_v1/targets.json");
const USE: &str = include_str!("../../tests/fixtures/secret_rule_port_v1/use.json");
const SUMS: &str = include_str!("../../tests/fixtures/secret_rule_port_v1/SHA256SUMS");

/// Answers every call with `reply` and keeps the calls.
struct Recorded {
    reply: Value,
    calls: Mutex<Vec<Value>>,
}

impl Recorded {
    fn call(&self, method: &str, params: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        self.calls
            .lock()
            .unwrap()
            .push(json!({"method": method, "params": params}));
        Ok(Zeroizing::new(serde_json::to_vec(&self.reply).unwrap()))
    }
}

impl SecretUseTransport for Recorded {
    fn secret_use(&self, params: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        self.call("secret.use", params)
    }
    fn secret_targets(&self, params: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        self.call("secret.targets", params)
    }
}

fn vault(reply: Value) -> (Arc<Recorded>, SubcSecretVault) {
    let transport = Arc::new(Recorded {
        reply,
        calls: Mutex::default(),
    });
    (transport.clone(), SubcSecretVault::new(transport))
}

/// The recordings leave out the member that wraps a reply on the wire.
fn wrapped(reply: &Value) -> Value {
    json!({ "result": reply })
}

fn scope(request: &Value) -> SecretScope {
    SecretScope::from_stamp(&serde_json::from_value(request["params"]["stamp"].clone()).unwrap())
}

fn targets(entries: Value) -> PortTargets {
    PortTargets::from_entries(entries.as_array().unwrap())
}

#[test]
fn the_vendored_samples_are_the_recorded_bytes() {
    let sums: Vec<_> = [("targets.json", TARGETS), ("use.json", USE)]
        .map(|(name, text)| format!("{:x}  {name}", Sha256::digest(text)))
        .to_vec();
    assert_eq!(SUMS.lines().collect::<Vec<_>>(), sums);
}

#[test]
fn recorded_targets_name_the_ports_to_open() {
    let cases: Vec<Value> = serde_json::from_str(TARGETS).unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let exchange = &case["exchange"];
        let names: Vec<String> =
            serde_json::from_value(exchange["request"]["params"]["names"].clone()).unwrap();
        let (transport, vault) = vault(wrapped(&exchange["reply"]));
        let known = vault
            .port_targets(&scope(&exchange["request"]), &names)
            .unwrap();
        assert_eq!(
            *transport.calls.lock().unwrap(),
            [exchange["request"].clone()]
        );
        for (host, port, listed) in [
            ("nas.home.example", 8443, true),
            ("nas.home.example", 80, true),
            ("nas.home.example", 8444, false),
            ("other.home.example", 8443, false),
            ("[2001:db8::1]", 8443, true),
            // Another spelling of the same address.
            ("[2001:db8:0:0::1]", 8443, true),
            ("[2001:db8::2]", 8443, false),
            ("192.0.2.10", 8443, false),
        ] {
            assert_eq!(
                known.contains(host, port),
                listed && case["case"] == "every-key",
                "{} {host}:{port}",
                case["case"]
            );
        }
    }
}

#[test]
fn recorded_uses_send_the_port_and_read_every_answer() {
    let cases: Vec<Value> = serde_json::from_str(USE).unwrap();
    assert_eq!(cases.len(), 4);
    for case in cases {
        let name = case["request"]["params"]["name"].as_str().unwrap();
        let ask = |request: &Value, reply: Value| {
            let recorded = &request["params"]["target"];
            // As a proxy or fetch builds it from the URL's spelling. The
            // recordings leave port 443 out, and AFT writes it.
            let target = ApiKeyTarget {
                scheme: "https".into(),
                host: vault_host(&url_host(recorded["host"].as_str().unwrap())),
                port: recorded
                    .get("port")
                    .map(|port| port.as_u64().unwrap() as u16),
                path: recorded["path"].as_str().unwrap().into(),
            };
            let (transport, vault) = vault(reply);
            let answer = vault.use_secret(&scope(request), name, &target);
            assert_eq!(*transport.calls.lock().unwrap(), [request.clone()]);
            answer
        };
        let UseAnswer::ApprovalRequired(pending) =
            ask(&case["request"], wrapped(&case["approval_required"]))
        else {
            panic!("{name} needs an approval first")
        };
        assert_eq!(
            pending.statement_b64url,
            case["approval_required"]["statement_b64url"]
        );
        let UseAnswer::Released(key) = ask(&case["request"], wrapped(&case["released"])) else {
            panic!("{name} is released after the approval")
        };
        assert_eq!(key.location, "header:x-api-key");
        assert_eq!(key.material(), b"example-service-key-0001");
        let other = &case["other_port"];
        assert!(matches!(
            ask(&other["request"], wrapped(&other["reply"])),
            UseAnswer::NotFound(Some(NotFoundReason::OtherDestination))
        ));
    }
}

#[test]
fn a_wildcard_and_a_refused_entry_mean_what_the_rules_library_says() {
    let known = targets(json!([
        {"host": "*.home.example", "port": 8443},
        {"host": "127.0.0.1", "port": 8443},
        {"host": "169.254.169.254", "port": 80},
        {"host": "[2001:db8::1]", "port": 8443},
        {"host": "late.example", "port": 8443, "scheme": "http"},
        {"host": "zero.example", "port": 0},
        {"host": "default.example", "port": 443},
        {"port": 8443},
        "nas.home.example:8443",
    ]));
    assert!(known.contains("nas.home.example", 8443));
    for (host, port) in [
        ("nas.home.example", 9443),
        ("home.example", 8443),
        ("a.nas.home.example", 8443),
        ("127.0.0.1", 8443),
        ("169.254.169.254", 80),
        ("[2001:db8::1]", 8443),
        ("late.example", 8443),
        ("zero.example", 0),
        ("default.example", 443),
    ] {
        assert!(!known.contains(host, port), "{host}:{port}");
    }
}

#[test]
fn many_names_are_asked_in_the_vaults_portions_and_a_refusal_keeps_its_code() {
    let cases: Vec<Value> = serde_json::from_str(TARGETS).unwrap();
    let request = &cases[0]["exchange"]["request"];
    let names: Vec<_> = (0..65).map(|index| format!("key-{index}")).collect();
    let (transport, vault_of_two) = vault(wrapped(&cases[0]["exchange"]["reply"]));
    let known = vault_of_two.port_targets(&scope(request), &names).unwrap();
    assert!(known.contains("nas.home.example", 8443));
    let sizes: Vec<_> = transport
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call["params"]["names"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, [64, 1]);
    for (reply, code) in [
        (
            json!({"code":"unknown_method","message":"x"}),
            UNKNOWN_METHOD,
        ),
        (
            json!({"result":{"error":{"code":"not_found","class":"permanent","reason":"no_fonso"}}}),
            "not_found",
        ),
        (json!({"result":{}}), "unreadable_reply"),
    ] {
        let (_, vault) = vault(reply);
        let fault = vault.port_targets(&scope(request), &names).unwrap_err();
        assert_eq!(fault.code(), code);
    }
}
