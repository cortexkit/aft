//! The sealed-text wire codec. Private keys and opened text never leave memory.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hpke::{
    aead::{AeadTag, ChaCha20Poly1305},
    kdf::HkdfSha256,
    kem::X25519HkdfSha256,
    Deserializable, Kem, OpModeR, Serializable,
};
use serde::Deserialize;
use serde_json::{json, Value};
use zeroize::{Zeroize, Zeroizing};

pub const SUITE: &str = "X25519-HKDF-SHA256/HKDF-SHA256/ChaCha20-Poly1305";
const VERSION: &str = "ck-sealed-text/v1";

/// Errors contain no peer text, ciphertext, key material or plaintext.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedTextError {
    InvalidField,
    InvalidMaxBytes,
    RandomUnavailable,
    InvalidCard,
    UnsupportedSuite,
    BindingMismatch,
    MissingInput,
    MalformedInput,
    InvalidLength,
    AuthenticationFailed,
}

impl SealedTextError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidField | Self::InvalidMaxBytes | Self::InvalidCard => {
                "secret_request_invalid"
            }
            Self::RandomUnavailable => "secret_approval_unavailable",
            _ => "secret_not_delivered",
        }
    }
}

/// One card's affine recipient key. Keep it with the open card, not in a cache.
///
/// Opening consumes the key, including on failure. Dropping it on card end or
/// shutdown wipes it. There is deliberately no formatting or cloning API.
///
/// ```compile_fail
/// use aft::local_secret::sealed_text::SealedText;
/// let key = SealedText::new("password", "Password", 1024).unwrap();
/// let record = serde_json::json!({});
/// let _ = key.open("el_1", 0, &record);
/// let _ = key.open("el_1", 0, &record); // the first open consumed the key
/// ```
pub struct SealedText {
    private_key: <X25519HkdfSha256 as Kem>::PrivateKey,
    input: Value,
    field: String,
    max_bytes: usize,
    #[cfg(any(test, feature = "test-support"))]
    _drop_probe: Option<DropProbe>,
}

#[cfg(any(test, feature = "test-support"))]
struct DropProbe(std::sync::Arc<std::sync::atomic::AtomicBool>);

#[cfg(any(test, feature = "test-support"))]
impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl SealedText {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_drop(&mut self, probe: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self._drop_probe = Some(DropProbe(probe));
    }

    pub fn new(field: &str, label: &str, max_bytes: usize) -> Result<Self, SealedTextError> {
        if field.is_empty() || label.is_empty() {
            return Err(SealedTextError::InvalidField);
        }
        if !(1..=4096).contains(&max_bytes) {
            return Err(SealedTextError::InvalidMaxBytes);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut()).map_err(|_| SealedTextError::RandomUnavailable)?;
        let (private_key, public) = X25519HkdfSha256::derive_keypair(seed.as_ref());
        Ok(Self {
            private_key,
            input: json!({
                "kind": "sealed_text", "id": field, "label": label, "max_bytes": max_bytes,
                "hpke": {"suite": SUITE, "public_key": URL_SAFE_NO_PAD.encode(public.to_bytes())}
            }),
            field: field.to_owned(),
            max_bytes,
            #[cfg(any(test, feature = "test-support"))]
            _drop_probe: None,
        })
    }

    /// The single entry to put in an ordinary consent card's `inputs` list.
    pub fn input(&self) -> &Value {
        &self.input
    }

    /// Drop the key without reading an answer (decline, expiry, withdrawal or stop).
    pub fn end(self) {}

    /// Open Cingulate's read-back to AFT using the id returned by consent.request
    /// and the round retained by the approval broker.
    /// Neither binding value is taken from the answer. Bytes are decrypted in
    /// place inside a zeroing allocation, without trimming or normalization.
    pub fn open(
        self,
        elicitation_id: &str,
        round: u64,
        record: &Value,
    ) -> Result<Zeroizing<Vec<u8>>, SealedTextError> {
        // JSON canonicalization represents numbers as IEEE-754 doubles.
        if round > 9_007_199_254_740_991 {
            return Err(SealedTextError::BindingMismatch);
        }
        if self.input["hpke"]["suite"].as_str() != Some(SUITE) {
            return Err(SealedTextError::UnsupportedSuite);
        }
        if record["kind"].as_str() != Some("consent")
            || record["state"].as_str() != Some("answered")
            || record
                .get("elicitation_id")
                .is_some_and(|id| id.as_str() != Some(elicitation_id))
            || record.get("round").map_or(Some(0), Value::as_u64) != Some(round)
        {
            return Err(SealedTextError::BindingMismatch);
        }
        let inputs = record
            .get("answer_inputs")
            .and_then(Value::as_array)
            .ok_or(SealedTextError::MissingInput)?;
        if inputs.is_empty() {
            return Err(SealedTextError::MissingInput);
        }
        if inputs.len() != 1 {
            return Err(SealedTextError::MalformedInput);
        }
        let input: AnswerInput = serde_json::from_value(inputs[0].clone())
            .map_err(|_| SealedTextError::MalformedInput)?;
        if input.id != self.field {
            return Err(SealedTextError::BindingMismatch);
        }
        let info = binding_info(elicitation_id, &self.field, round, VERSION);
        self.open_input(&input.enc, &input.ciphertext, &info)
    }

    fn open_input(
        &self,
        enc: &str,
        ciphertext: &str,
        info: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, SealedTextError> {
        if enc.len() != 43 {
            return Err(SealedTextError::InvalidLength);
        }
        let enc = URL_SAFE_NO_PAD
            .decode(enc)
            .map_err(|_| SealedTextError::MalformedInput)?;
        if enc.len() != 32 {
            return Err(SealedTextError::InvalidLength);
        }
        // Bound the allocation before decoding. The tag adds exactly 16 bytes.
        if ciphertext.len() > ((self.max_bytes + 16) * 4).div_ceil(3) {
            return Err(SealedTextError::InvalidLength);
        }
        let mut bytes = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(ciphertext)
                .map_err(|_| SealedTextError::MalformedInput)?,
        );
        if !(17..=self.max_bytes + 16).contains(&bytes.len()) {
            return Err(SealedTextError::InvalidLength);
        }
        let enc = <X25519HkdfSha256 as Kem>::EncappedKey::from_bytes(&enc)
            .map_err(|_| SealedTextError::MalformedInput)?;
        let mut receiver = hpke::setup_receiver::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
            &OpModeR::Base,
            &self.private_key,
            &enc,
            info,
        )
        .map_err(|_| SealedTextError::AuthenticationFailed)?;
        let plaintext_len = bytes.len() - 16;
        let tag = AeadTag::<ChaCha20Poly1305>::from_bytes(&bytes[plaintext_len..])
            .map_err(|_| SealedTextError::MalformedInput)?;
        receiver
            .open_in_place_detached(&mut bytes[..plaintext_len], &[], &tag)
            .map_err(|_| SealedTextError::AuthenticationFailed)?;
        bytes[plaintext_len..].zeroize();
        bytes.truncate(plaintext_len);
        Ok(bytes)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerInput {
    id: String,
    enc: String,
    ciphertext: String,
}

fn binding_info(card: &str, field: &str, round: u64, version: &str) -> Vec<u8> {
    // This closed schema has lexically ordered ASCII keys and an integer round,
    // so serde's JSON string escaping gives the RFC 8785 bytes without a general
    // canonicalizer (in particular, it leaves non-ASCII characters unescaped).
    format!(
        "{{\"card\":{},\"field\":{},\"round\":{round},\"v\":{}}}",
        serde_json::to_string(card).expect("JSON string"),
        serde_json::to_string(field).expect("JSON string"),
        serde_json::to_string(version).expect("JSON string"),
    )
    .into_bytes()
}

/// Attach exactly one input without changing the broker's card wording.
pub fn request_params(mut params: Value, key: &SealedText) -> Result<Value, SealedTextError> {
    if params["kind"].as_str() != Some("consent") || params.get("inputs").is_some() {
        return Err(SealedTextError::InvalidCard);
    }
    params["inputs"] = json!([key.input()]);
    Ok(params)
}

pub fn release_params(elicitation_id: &str) -> Value {
    json!({"elicitation_id": elicitation_id})
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod fixtures {
    use super::*;

    pub(super) const APPROVE: &str =
        include_str!("../../../aft/tests/fixtures/sealed-text-v1.1/approve-request.json");

    pub fn fixture_key(max_bytes: usize) -> SealedText {
        let mut key = SealedText::new("password", "Password", max_bytes).unwrap();
        let hex = "005f1745058397e767449339f0e3910c1f945e96456260f688182a904313412c";
        let mut private_bytes = Zeroizing::new([0u8; 32]);
        for (i, byte) in private_bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        key.private_key =
            <X25519HkdfSha256 as Kem>::PrivateKey::from_bytes(private_bytes.as_ref()).unwrap();
        key.input["hpke"]["public_key"] =
            json!(URL_SAFE_NO_PAD.encode(X25519HkdfSha256::sk_to_pk(&key.private_key).to_bytes()));
        key
    }

    pub fn fixture_record() -> Value {
        let request: Value = serde_json::from_str(APPROVE).unwrap();
        json!({
            "kind": "consent", "state": "answered", "elicitation_id": "el_1", "round": 0,
            "answer_inputs": request["params"]["inputs"]
        })
    }

    pub fn fixture_key_for(field: &str, label: &str, max_bytes: usize) -> SealedText {
        let mut key = fixture_key(max_bytes);
        key.field = field.to_owned();
        key.input["id"] = json!(field);
        key.input["label"] = json!(label);
        key
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use sha2::{Digest, Sha256};
    const README: &str = include_str!("../../../aft/tests/fixtures/sealed-text-v1.1/README.md");

    #[test]
    fn tagged_vector_bytes_and_key_pair_are_pinned() {
        assert_eq!(
            format!("{:x}", Sha256::digest(APPROVE.as_bytes())),
            "fe388998386685aec54631e820171a287223f745cb9ec923d6afa9802f7f34bb"
        );
        assert_eq!(
            format!("{:x}", Sha256::digest(README.as_bytes())),
            "aff21b0cd25227b46b6832d50448f13f29a2c1aba976411d95da01cb75602aa1"
        );
        let key = fixture_key(1024);
        assert!(std::mem::needs_drop::<<X25519HkdfSha256 as Kem>::PrivateKey>());
        let public = X25519HkdfSha256::sk_to_pk(&key.private_key).to_bytes();
        let hex: String = public.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            hex,
            "d3fbeddb8b14ac9b47cc931184a92e03b08077adbcb9719101e0105af4c64a5c"
        );
        assert!(README.contains(&hex));
    }

    #[test]
    fn tagged_approve_opens_with_contract_info_and_empty_aad() {
        let opened = fixture_key(1024)
            .open("el_1", 0, &fixture_record())
            .unwrap();
        assert_eq!(opened.as_slice(), b"invented-sudo-password");
        assert_eq!(
            binding_info("el_1", "password", 0, VERSION),
            br#"{"card":"el_1","field":"password","round":0,"v":"ck-sealed-text/v1"}"#
        );
    }

    #[test]
    fn tagged_approve_refuses_empty_info_and_every_swapped_binding() {
        let record = fixture_record();
        let input = &record["answer_inputs"][0];
        let key = fixture_key(1024);
        for info in [
            Vec::new(),
            binding_info("el_other", "password", 0, VERSION),
            binding_info("el_1", "passphrase", 0, VERSION),
            binding_info("el_1", "password", 1, VERSION),
            binding_info("el_1", "password", 0, "ck-sealed-text/v2"),
        ] {
            assert_eq!(
                key.open_input(
                    input["enc"].as_str().unwrap(),
                    input["ciphertext"].as_str().unwrap(),
                    &info
                )
                .unwrap_err(),
                SealedTextError::AuthenticationFailed
            );
        }
    }

    #[test]
    fn fresh_card_keys_and_exact_input_definition() {
        let first = SealedText::new("password", "Password for a user", 1024).unwrap();
        let second = SealedText::new("password", "Password for a user", 1024).unwrap();
        assert_ne!(
            first.input()["hpke"]["public_key"],
            second.input()["hpke"]["public_key"]
        );
        let public =
            URL_SAFE_NO_PAD.encode(X25519HkdfSha256::sk_to_pk(&first.private_key).to_bytes());
        assert_eq!(
            first.input(),
            &json!({
                "kind": "sealed_text", "id": "password", "label": "Password for a user", "max_bytes": 1024,
                "hpke": {"suite": SUITE, "public_key": public}
            })
        );
        assert_eq!(URL_SAFE_NO_PAD.decode(&public).unwrap().len(), 32);
        first.end();
        second.end();
        for cap in [0, 4097, usize::MAX] {
            assert!(matches!(
                SealedText::new("password", "Password", cap),
                Err(SealedTextError::InvalidMaxBytes)
            ));
        }
        for cap in [1, 4096] {
            SealedText::new("password", "Password", cap).unwrap().end();
        }
        assert!(matches!(
            SealedText::new("", "Password", 1),
            Err(SealedTextError::InvalidField)
        ));
    }

    #[test]
    fn malformed_missing_or_oversized_values_are_not_delivered() {
        let base = fixture_record();
        let cases = [
            ("missing", SealedTextError::MissingInput),
            ("empty", SealedTextError::MissingInput),
            ("two", SealedTextError::MalformedInput),
            ("unknown", SealedTextError::MalformedInput),
            ("field", SealedTextError::BindingMismatch),
            ("enc_encoding", SealedTextError::MalformedInput),
            ("enc_length", SealedTextError::InvalidLength),
            ("ciphertext_encoding", SealedTextError::MalformedInput),
            ("empty_plaintext", SealedTextError::InvalidLength),
            ("card", SealedTextError::BindingMismatch),
            ("round", SealedTextError::BindingMismatch),
            ("tampered", SealedTextError::AuthenticationFailed),
        ];
        for (case, expected) in cases {
            let mut record = base.clone();
            match case {
                "missing" => {
                    record.as_object_mut().unwrap().remove("answer_inputs");
                }
                "empty" => record["answer_inputs"] = json!([]),
                "two" => {
                    record["answer_inputs"] =
                        json!([base["answer_inputs"][0], base["answer_inputs"][0]])
                }
                "unknown" => record["answer_inputs"][0]["suite"] = json!("other"),
                "field" => record["answer_inputs"][0]["id"] = json!("other"),
                "enc_encoding" => record["answer_inputs"][0]["enc"] = json!("!".repeat(43)),
                "enc_length" => record["answer_inputs"][0]["enc"] = json!("AA"),
                "ciphertext_encoding" => {
                    record["answer_inputs"][0]["ciphertext"] = json!("!".repeat(25))
                }
                "empty_plaintext" => {
                    record["answer_inputs"][0]["ciphertext"] =
                        json!(URL_SAFE_NO_PAD.encode([0; 16]))
                }
                "card" => record["elicitation_id"] = json!("el_other"),
                "round" => record["round"] = json!(1),
                "tampered" => {
                    record["answer_inputs"][0]["ciphertext"] =
                        json!(URL_SAFE_NO_PAD.encode([0; 37]))
                }
                _ => unreachable!(),
            }
            assert_eq!(
                fixture_key(1024).open("el_1", 0, &record).unwrap_err(),
                expected,
                "{case}"
            );
            assert_eq!(expected.code(), "secret_not_delivered");
        }
        assert_eq!(
            fixture_key(20).open("el_1", 0, &base).unwrap_err(),
            SealedTextError::InvalidLength
        );
        assert_eq!(
            fixture_key(22).open("el_1", 0, &base).unwrap().as_slice(),
            b"invented-sudo-password"
        );
        let mut key = fixture_key(1024);
        key.input["hpke"]["suite"] = json!("unknown");
        assert_eq!(
            key.open("el_1", 0, &base).unwrap_err(),
            SealedTextError::UnsupportedSuite
        );
        assert_eq!(
            SealedText::new("password", "Password", 1024)
                .unwrap()
                .open("el_1", 0, &base)
                .unwrap_err(),
            SealedTextError::AuthenticationFailed
        );
    }

    #[test]
    fn only_ordinary_cards_accept_one_input_and_release_is_snake_case() {
        let key = fixture_key(1024);
        let base = json!({"kind": "consent", "title": "Title", "body": "Body"});
        let mut expected = base.clone();
        expected["inputs"] = json!([key.input()]);
        assert_eq!(request_params(base, &key).unwrap(), expected);
        for kind in ["secret_use", "manifest_binding", "config_plan"] {
            assert_eq!(
                request_params(json!({"kind": kind}), &key).unwrap_err(),
                SealedTextError::InvalidCard
            );
        }
        assert_eq!(
            request_params(expected, &key).unwrap_err(),
            SealedTextError::InvalidCard
        );
        assert_eq!(release_params("el_1"), json!({"elicitation_id": "el_1"}));
    }
}
