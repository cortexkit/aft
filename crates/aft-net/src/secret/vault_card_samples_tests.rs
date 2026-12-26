//! The vault's own recordings of cards it filed, replayed through AFT's request
//! loop. `sudo` and `ssh_sign` run through the approval broker's tests instead.

use super::requests::{ApprovalClock, ApprovalMetadata, RequestSecrets, UseError};
use super::*;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SUMS: &str =
    include_str!("../../tests/fixtures/secret/secret-use-fleet-v1-pretag/SHA256SUMS");
const FILES: [(&str, &str); 2] = [
    (
        "README.md",
        include_str!("../../tests/fixtures/secret/secret-use-fleet-v1-pretag/README.md"),
    ),
    (
        "samples.json",
        include_str!("../../tests/fixtures/secret/secret-use-fleet-v1-pretag/samples.json"),
    ),
];

#[test]
fn the_samples_are_the_bytes_that_the_vault_recorded() {
    use sha2::{Digest, Sha256};
    assert_eq!(SUMS.lines().count(), FILES.len());
    for (name, text) in FILES {
        let line = format!("{:x}  {name}", Sha256::digest(text));
        assert!(SUMS.lines().any(|own| own == line), "{line}");
    }
}

/// Every ask gets the next recorded reply, and the clock shows the time at
/// which the vault gave it. After the last step its reply repeats.
struct Recorded {
    steps: Vec<Value>,
    asks: AtomicUsize,
    now: Arc<AtomicU64>,
}

impl SecretUseTransport for Recorded {
    fn secret_use(&self, params: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        let index = self.asks.fetch_add(1, Ordering::SeqCst);
        let step = &self.steps[index.min(self.steps.len() - 1)];
        let mut recorded = step["request"]["params"].clone();
        // AFT leaves out the coverage when it is the default one.
        assert_eq!(
            recorded.as_object_mut().unwrap().remove("coverage"),
            Some("scope".into())
        );
        assert_eq!(params, recorded);
        self.now
            .store(step["at_ms"].as_u64().unwrap(), Ordering::SeqCst);
        Ok(zeroize::Zeroizing::new(
            serde_json::to_vec(&step["response"]).unwrap(),
        ))
    }
}

struct Clock(Arc<AtomicU64>);

impl ApprovalClock for Clock {
    fn deadline(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, PartialEq)]
enum End {
    Released,
    Declined,
    TooMany,
    Expired,
    NoCard,
    /// A new card is open, and the request waits for the person.
    AskedAgain,
}

/// Run one request against the next recorded steps, and say how it ended.
async fn request(vault: &Arc<Recorded>) -> End {
    let params = &vault.steps[0]["request"]["params"];
    let target: ApiKeyTarget = serde_json::from_value(params["target"].clone()).unwrap();
    let scope = SecretScope::from_stamp(&serde_json::from_value(params["stamp"].clone()).unwrap());
    let client = Arc::new(SubcSecretVault::new(vault.clone()));
    // Without a consent context, AFT couldn't file a card of its own.
    let secrets = RequestSecrets::new(client, scope, None)
        .with_clock(Some(Arc::new(Clock(vault.now.clone()))));
    let card = Mutex::new(None);
    let label = params["name"].as_str().unwrap();
    let asked = secrets.use_planned_with_metadata(
        label,
        &target,
        |_| Ok(()),
        |_| Ok(()),
        |_| async { Ok(()) },
        |metadata: Option<ApprovalMetadata>| {
            *card.lock().unwrap() = metadata.and_then(|metadata| metadata.request_id);
        },
    );
    tokio::pin!(asked);
    // The last recorded reply of a case can be a new card. Look at the wait for
    // it before the next ask, for which there is no reply. The asks are two
    // seconds apart, and each look falls between two of them.
    let second = Duration::from_secs(1);
    let mut looks = tokio::time::interval_at(tokio::time::Instant::now() + second, 2 * second);
    loop {
        tokio::select! {
            biased;
            answer = &mut asked => return match answer {
                Ok(UseAnswer::Released(key)) => {
                    assert_eq!(key.material(), b"fixture-service-key");
                    assert_eq!(key.location, "authorization_bearer");
                    End::Released
                }
                Ok(UseAnswer::Failed(fault)) if fault.code() == "pending_limit" => End::TooMany,
                Ok(UseAnswer::Failed(fault)) if fault.code() == "no_card_saved" => End::NoCard,
                Err(UseError::Declined) => End::Declined,
                Err(UseError::Expired) => End::Expired,
                other => panic!("{other:?}"),
            },
            _ = looks.tick() => {
                let index = vault.asks.load(Ordering::SeqCst).min(vault.steps.len()) - 1;
                let reply = &vault.steps[index]["response"]["result"];
                let open = reply["request_id"].as_str();
                assert_eq!(card.lock().unwrap().as_deref(), open);
                assert_eq!(secrets.waiting(), usize::from(open.is_some()));
                if index == vault.steps.len() - 1 && open.is_some() {
                    return End::AskedAgain;
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn every_recorded_use_of_a_key_ends_as_the_vault_means_it() {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../tests/fixtures/secret/secret-use-fleet-v1-pretag/samples.json"
    ))
    .unwrap();
    let mut keys = 0;
    for case in &cases {
        let name = case["case"].as_str().unwrap();
        if case["caller"] != "reserved:aft" || matches!(name, "sudo" | "ssh_sign") {
            continue;
        }
        keys += 1;
        let steps = case["steps"].as_array().unwrap().clone();
        // Each entry is one request: how many asks it took, and its end.
        let expected = match name {
            "approved_for_an_hour" => vec![(4, End::Released), (1, End::Released)],
            "approved_once" => vec![(2, End::Released), (1, End::AskedAgain)],
            "declined" => vec![(2, End::Declined), (1, End::Declined), (1, End::AskedAgain)],
            "too_many_open" => vec![(1, End::TooMany)],
            "card_ran_out" => vec![(3, End::Expired)],
            // Two recorded asks, and four more until ten seconds are over.
            "no_card" => vec![(6, End::NoCard)],
            other => panic!("a new case: {other}"),
        };
        let vault = Arc::new(Recorded {
            now: Arc::new(AtomicU64::new(steps[0]["at_ms"].as_u64().unwrap())),
            steps,
            asks: AtomicUsize::new(0),
        });
        for (asks, end) in expected {
            let before = vault.asks.load(Ordering::SeqCst);
            assert_eq!(request(&vault).await, end, "{name}");
            assert_eq!(vault.asks.load(Ordering::SeqCst) - before, asks, "{name}");
        }
        assert!(
            vault.asks.load(Ordering::SeqCst) >= vault.steps.len(),
            "{name}: every recorded step was asked for"
        );
    }
    assert_eq!(keys, 6);
}

/// Cards that the person answers hours later. AFT must neither end such a card
/// before the vault does nor take a repeated question for a new card.
#[test]
fn a_card_that_waits_for_a_day_keeps_the_end_that_the_vault_gave_it() {
    use super::consent::card_end_ms;
    use super::vault_card::{Step, VaultCardWait};
    use super::wire::{parse_reply, SecretUseReply};
    use sha2::{Digest, Sha256};

    let text = include_str!("../../tests/fixtures/secret/secret-card-day-v1/cases.json");
    let sums = include_str!("../../tests/fixtures/secret/secret-card-day-v1/SHA256SUMS");
    assert_eq!(
        sums.trim_end(),
        format!("{:x}  cases.json", Sha256::digest(text))
    );
    let samples: Value = serde_json::from_str(text).unwrap();
    let cases = samples["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let name = &case["case"];
        let mut wait = VaultCardWait::default();
        for use_of_it in ["first_use", "repeat"] {
            let step = &case[use_of_it];
            let Ok(SecretUseReply::CardFiled(card)) = parse_reply(&step["reply"]) else {
                panic!("{name} {use_of_it}: no card");
            };
            let now = step["at_ms"].as_u64().unwrap();
            assert_eq!(wait.card(&card, now), Step::AskAgain, "{name} {use_of_it}");
            assert_eq!(
                Some(card_end_ms(card.expires_at_ms, now)),
                step["reply"]["expires_at_ms"].as_u64(),
                "{name} {use_of_it}"
            );
        }
    }
}
