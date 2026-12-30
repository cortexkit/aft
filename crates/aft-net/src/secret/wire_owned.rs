//! Owned daemon reply parsing: encoded credentials are wiped even on refusals.

use super::wire::*;
use serde::{Deserialize, Deserializer};
use zeroize::{Zeroize, Zeroizing};

// Borrowing while deserializing from the zeroizing wire buffer avoids a second
// ordinary String owner before the credential enters its zeroizing owner.
pub(crate) struct Text(Zeroizing<String>);
impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // RawValue borrows the wire bytes without serde_json's ordinary decoded
        // string scratch buffer, including when the peer uses JSON escapes.
        let raw = <&serde_json::value::RawValue>::deserialize(d)?;
        let raw = raw.get();
        if !raw.starts_with('"') || !raw.ends_with('"') {
            return Err(serde::de::Error::custom("expected a string"));
        }
        let mut text = Zeroizing::new(String::with_capacity(raw.len() - 2));
        let mut chars = raw[1..raw.len() - 1].chars();
        fn hex(chars: &mut std::str::Chars<'_>) -> Option<u32> {
            (0..4).try_fold(0, |value, _| Some(value * 16 + chars.next()?.to_digit(16)?))
        }
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                text.push(ch);
                continue;
            }
            let decoded = match chars.next() {
                Some('"') => '"',
                Some('\\') => '\\',
                Some('/') => '/',
                Some('b') => '\u{0008}',
                Some('f') => '\u{000c}',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('u') => {
                    let mut code = hex(&mut chars)
                        .ok_or_else(|| serde::de::Error::custom("invalid escape"))?;
                    if (0xd800..=0xdbff).contains(&code) {
                        if chars.next() != Some('\\') || chars.next() != Some('u') {
                            return Err(serde::de::Error::custom("invalid surrogate"));
                        }
                        let low = hex(&mut chars)
                            .filter(|low| (0xdc00..=0xdfff).contains(low))
                            .ok_or_else(|| serde::de::Error::custom("invalid surrogate"))?;
                        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    }
                    char::from_u32(code)
                        .ok_or_else(|| serde::de::Error::custom("invalid character"))?
                }
                _ => return Err(serde::de::Error::custom("invalid escape")),
            };
            text.push(decoded);
        }
        Ok(Text(text))
    }
}
impl Text {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn into_bytes(mut self) -> Vec<u8> {
        std::mem::take(&mut *self.0).into_bytes()
    }
}
impl Drop for Text {
    fn drop(&mut self) {
        self.0.zeroize();
        #[cfg(any(test, feature = "test-support"))]
        WIPES.with(|n| n.set(n.get() + 1));
    }
}
#[cfg(any(test, feature = "test-support"))]
thread_local! { pub static WIPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(default, deserialize_with = "present")]
    result: Option<ResultBody>,
    #[serde(default, deserialize_with = "present")]
    code: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    message: Option<Text>,
}
/// A refusal releases nothing, so a member that AFT doesn't know is ignored:
/// the vault can say more about a refusal without an older AFT misreading it.
/// The replies that release something keep their closed key sets.
#[derive(Deserialize)]
struct Failure {
    code: Text,
    class: Option<Text>,
    #[serde(default, deserialize_with = "read_reasons")]
    reason: Reasons,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ResultBody {
    #[serde(default, deserialize_with = "present")]
    status: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    kind: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    key_b64url: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    location: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    username: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    password: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    totp: Option<Option<Text>>,
    #[serde(default, deserialize_with = "present")]
    request_id: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    statement_b64url: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    expires_at_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    error: Option<Failure>,
}
fn malformed() -> ReplyError {
    ReplyError::Malformed {
        detail: "the reply does not match the contract".into(),
    }
}
impl ResultBody {
    fn count(&self) -> usize {
        [
            self.status.is_some(),
            self.kind.is_some(),
            self.key_b64url.is_some(),
            self.location.is_some(),
            self.username.is_some(),
            self.password.is_some(),
            self.totp.is_some(),
            self.request_id.is_some(),
            self.statement_b64url.is_some(),
            self.expires_at_ms.is_some(),
            self.error.is_some(),
        ]
        .into_iter()
        .filter(|v| *v)
        .count()
    }
    fn reply(self) -> Result<SecretUseAnswer, ReplyError> {
        let count = self.count();
        if let Some(error) = &self.error {
            if count != 1 {
                return Err(malformed());
            }
            return Ok(SecretUseAnswer::Refused(VaultError {
                // A code AFT doesn't know is still a refusal. Only text in a
                // code's form is kept, so it can go into the log.
                code: vault_code(error.code.as_str()).into(),
                class: match error.class.as_ref().map(Text::as_str) {
                    None => None,
                    Some("permanent") => Some("permanent".into()),
                    Some("transient") => Some("transient".into()),
                    Some("context_overflow") => Some("context_overflow".into()),
                    _ => return Err(malformed()),
                },
                reason: error.reason.not_found,
                card_reason: error.reason.card,
            }));
        }
        fn text(v: &Option<Text>) -> Result<&str, ReplyError> {
            v.as_ref().map(Text::as_str).ok_or_else(malformed)
        }
        let reply = match text(&self.status)? {
            "released" => match text(&self.kind)? {
                "agent_api_key" if count == 4 => {
                    SecretUseReply::ReleasedApiKey(ReleasedApiKey::new(
                        text(&self.location)?.into(),
                        super::vault::Material::new(super::wire::decode_key(text(
                            &self.key_b64url,
                        )?)?),
                    ))
                }
                "site_login" if count == 4 + usize::from(self.totp.is_some()) => {
                    SecretUseReply::ReleasedLogin(ReleasedLogin {
                        username: text(&self.username)?.into(),
                        password: super::vault::Material::new(
                            text(&self.password)?.as_bytes().to_vec(),
                        ),
                        totp: self
                            .totp
                            .as_ref()
                            .and_then(|v| v.as_ref())
                            .map(|v| Zeroizing::new(v.as_str().into())),
                    })
                }
                _ => return Err(malformed()),
            },
            "approval_required" if count == 4 => {
                let request_id = text(&self.request_id)?;
                let statement = text(&self.statement_b64url)?;
                if !super::wire::is_ulid(request_id) || super::wire::decode_key(statement).is_err()
                {
                    return Err(malformed());
                }
                SecretUseReply::ApprovalRequired(ApprovalRequest {
                    request_id: request_id.into(),
                    statement_b64url: statement.into(),
                    expires_at_ms: self.expires_at_ms.ok_or_else(malformed)?,
                })
            }
            _ => return Err(malformed()),
        };
        Ok(SecretUseAnswer::Reply(reply))
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<SecretUseAnswer, ReplyError> {
    if let Some(card) = filed_card(bytes) {
        return Ok(SecretUseAnswer::Reply(SecretUseReply::CardFiled(card)));
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| malformed())?;
    match (envelope.result, envelope.code, envelope.message) {
        (Some(result), None, None) => result.reply(),
        (None, Some(code), Some(_message)) if code.as_str() == "invalid_params" => {
            Ok(SecretUseAnswer::Rejected(VaultTransportError {
                code: "invalid_params".into(),
                message: String::new(),
            }))
        }
        _ => Err(malformed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encoded_credentials_are_wiped_on_success_and_every_decode_failure() {
        for suffix in [
            "",
            ",\"unknown\":true",
            ",\"code\":\"not_found\",\"message\":\"no\"",
        ] {
            let bytes = Zeroizing::new(format!("{{\"result\":{{\"status\":\"released\",\"kind\":\"agent_api_key\",\"key_b64url\":\"c2stZXhhbXBsZQ\",\"location\":\"authorization_bearer\"}}{suffix}}}"));
            WIPES.with(|n| n.set(0));
            let answer = parse(bytes.as_bytes());
            assert_eq!(answer.is_ok(), suffix.is_empty());
            assert!(WIPES.with(|n| n.get()) >= 4);
        }
        let bytes = br#"{"result":{"status":"released","kind":"agent_api_key","key_b64url":"not valid!","location":"authorization_bearer"}}"#;
        WIPES.with(|n| n.set(0));
        assert!(matches!(parse(bytes), Err(ReplyError::BadKeyEncoding)));
        assert!(WIPES.with(|n| n.get()) >= 4);
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;
    #[test]
    fn owned_decoder_reads_every_sender_reply_golden_and_refuses_contradictory_outer_envelopes() {
        for golden in super::super::wire_tests::USE_GOLDENS.lines().skip(3) {
            let bytes = Zeroizing::new(format!("{{\"result\":{golden}}}"));
            let SecretUseAnswer::Reply(reply) = parse(bytes.as_bytes()).unwrap() else {
                panic!("a documented sender reply must decode");
            };
            assert_eq!(serde_json::to_string(&reply).unwrap(), golden);
            for extra in [
                ",\"unexpected\":null",
                ",\"code\":\"invalid_params\",\"message\":\"invalid params\"",
                ",\"error\":{}",
            ] {
                let body = format!("{{\"result\":{golden}{extra}}}");
                assert!(parse(body.as_bytes()).is_err());
                assert!(
                    super::super::wire::parse_answer(&serde_json::from_str(&body).unwrap())
                        .is_err()
                );
            }
        }
    }
}

#[cfg(test)]
mod escaped_tests {
    use super::*;
    #[test]
    fn escaped_credential_text_decodes_directly_into_its_zeroizing_owner() {
        let bytes = Zeroizing::new(br#"{"result":{"status":"released","kind":"agent_api_key","key_b64url":"\u00632stZXhhbXBsZQ","location":"authorization_bearer"}}"#.to_vec());
        let SecretUseAnswer::Reply(SecretUseReply::ReleasedApiKey(key)) = parse(&bytes).unwrap()
        else {
            panic!("escaped JSON credential is still strict base64url");
        };
        assert_eq!(key.material(), b"sk-example");
        let text: Text = serde_json::from_slice(br#""\ud83d\ude00\u002f\t""#).unwrap();
        assert_eq!(text.as_str(), "😀/\t");
        WIPES.with(|n| n.set(0));
        assert!(parse(br#"{"result":{"key_b64url":"c2stZXhhbXBsZQ","status":"released","kind":"agent_api_key","location":42}}"#).is_err());
        assert!(
            WIPES.with(|n| n.get()) >= 3,
            "earlier parsed credential fields are wiped when a later field is malformed"
        );
    }
}

#[cfg(test)]
mod classified_error_tests {
    use super::*;
    #[test]
    fn a_refusal_with_a_member_aft_does_not_know_keeps_its_code() {
        for (members, reason) in [
            (
                r#","reason":"unknown_name""#,
                Some(NotFoundReason::UnknownName),
            ),
            (
                r#","reason":"other_destination""#,
                Some(NotFoundReason::OtherDestination),
            ),
            (r#","reason":"no_fonso""#, Some(NotFoundReason::NoFonso)),
            ("", None),
            (r#","reason":"later""#, None),
            (r#","reason":null"#, None),
            (r#","reason":7"#, None),
            (r#","reason":{"a":["no_fonso"]}"#, None),
            (r#","later":"no_fonso""#, None),
        ] {
            let body = format!(
                r#"{{"result":{{"error":{{"class":"permanent","code":"not_found"{members}}}}}}}"#
            );
            let owned = parse(body.as_bytes()).unwrap();
            let shown = parse_answer(&serde_json::from_str(&body).unwrap()).unwrap();
            for answer in [owned, shown] {
                let SecretUseAnswer::Refused(error) = answer else {
                    panic!("{members} is a refusal");
                };
                assert_eq!(error.code, "not_found");
                assert_eq!(error.class.as_deref(), Some("permanent"));
                assert_eq!(error.reason, reason, "{members}");
            }
        }
    }

    /// The vault's own recordings: every `reason` it gives, for AFT and for
    /// other callers.
    #[test]
    fn every_recorded_refusal_reason_is_read() {
        let samples: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/secret/secret-use-reason-v1.1/samples.json"
        ))
        .unwrap();
        let samples = samples.as_array().unwrap();
        assert_eq!(samples.len(), 9);
        for sample in samples {
            let expected = match sample["case"].as_str().unwrap() {
                "unknown_name" => Some(NotFoundReason::UnknownName),
                "other_destination" => Some(NotFoundReason::OtherDestination),
                "no_fonso" => Some(NotFoundReason::NoFonso),
                "computer_removed" => Some(NotFoundReason::ComputerRemoved),
                "another_caller" => None,
                case => panic!("a case this test doesn't know: {case}"),
            };
            let body = serde_json::to_vec(&sample["response"]).unwrap();
            for answer in [
                parse(&body).unwrap(),
                parse_answer(&sample["response"]).unwrap(),
            ] {
                let SecretUseAnswer::Refused(error) = answer else {
                    panic!("{} is a refusal", sample["case"]);
                };
                assert_eq!(error.code, "not_found");
                assert_eq!(error.reason, expected, "{}", sample["case"]);
            }
        }
    }

    #[test]
    fn owned_error_decode_retains_only_a_static_classification_and_wipes_peer_detail() {
        const KEY: &str = "peer-error-credential-0123456789";
        WIPES.with(|count| count.set(0));
        let payload = Zeroizing::new(format!(r#"{{"code":"invalid_params","message":"{KEY}"}}"#));
        let answer = parse(payload.as_bytes()).unwrap();
        let SecretUseAnswer::Rejected(error) = answer else {
            panic!("classified module error")
        };
        assert_eq!(error.code, "invalid_params");
        assert!(
            error.message.is_empty(),
            "peer detail is discarded rather than copied into an ordinary String"
        );
        assert!(!format!("{error:?}").contains(KEY));
        assert!(WIPES.with(|count| count.get()) >= 2);
        // A code without a code's form still refuses, but none of its text stays.
        let payload = Zeroizing::new(format!(
            r#"{{"result":{{"error":{{"code":"{KEY}","class":"permanent"}}}}}}"#
        ));
        let SecretUseAnswer::Refused(error) = parse(payload.as_bytes()).unwrap() else {
            panic!("an unknown code is a refusal")
        };
        assert_eq!(error.code, "unlisted");
        assert!(!format!("{error:?}").contains(KEY));
        for payload in [
            format!(r#"{{"result":{{"error":{{"code":"not_found","class":"{KEY}"}}}}}}"#),
            format!(r#"{{"code":"{KEY}","message":"detail"}}"#),
        ] {
            let payload = Zeroizing::new(payload);
            let failure = parse(payload.as_bytes()).unwrap_err();
            assert!(!format!("{failure:?}").contains(KEY));
        }
    }

    #[test]
    fn owned_error_decode_preserves_every_documented_sender_refusal_classification() {
        for (code, class) in [
            ("not_found", "permanent"),
            ("limit_exceeded", "context_overflow"),
            ("secret_setup_incomplete", "permanent"),
            ("pending_limit", "transient"),
            ("store_error", "transient"),
        ] {
            let payload =
                format!(r#"{{"result":{{"error":{{"code":"{code}","class":"{class}"}}}}}}"#);
            let SecretUseAnswer::Refused(error) = parse(payload.as_bytes()).unwrap() else {
                panic!("sender refusal")
            };
            assert_eq!(error.code, code);
            assert_eq!(error.class.as_deref(), Some(class));
        }
    }

    #[test]
    fn a_refusal_keeps_the_reasons_aft_acts_on_and_ignores_every_other() {
        for (reason, expected) in [
            (r#""declined""#, Some(RefusalReason::Declined)),
            (r#""expired""#, Some(RefusalReason::Expired)),
            (r#""later""#, None),
            ("7", None),
            ("null", None),
            (r#"{"declined":true}"#, None),
        ] {
            let body = format!(
                r#"{{"result":{{"error":{{"code":"pending_limit","class":"transient","reason":{reason}}}}}}}"#
            );
            let SecretUseAnswer::Refused(owned) = parse(body.as_bytes()).unwrap() else {
                panic!("a refusal")
            };
            let SecretUseAnswer::Refused(value) =
                parse_answer(&serde_json::from_str(&body).unwrap()).unwrap()
            else {
                panic!("a refusal")
            };
            assert_eq!(owned.card_reason, expected, "{reason}");
            assert_eq!(value, owned);
        }
    }

    #[test]
    fn an_unknown_vault_error_keeps_only_a_code_shaped_code() {
        for (code, expected) in [
            ("grant_revocations_pending", "grant_revocations_pending"),
            (&*"a".repeat(40), &*"a".repeat(40)),
            (&*"a".repeat(41), "unlisted"),
            ("", "unlisted"),
            ("Upper", "unlisted"),
            ("with space", "unlisted"),
        ] {
            let body =
                format!(r#"{{"result":{{"error":{{"code":"{code}","class":"transient"}}}}}}"#);
            let SecretUseAnswer::Refused(error) = parse(body.as_bytes()).unwrap() else {
                panic!("a refusal")
            };
            assert_eq!(error.code, expected);
            assert!(error.is_transient());
        }
    }
}

#[cfg(test)]
mod filed_card_tests {
    use super::*;

    const ID: &str = "01HF7YAT000000000000000001";

    fn both(result: &str) -> [Result<SecretUseAnswer, ReplyError>; 2] {
        let body = format!(r#"{{"result":{result}}}"#);
        [
            parse(body.as_bytes()),
            parse_answer(&serde_json::from_str(&body).unwrap()),
        ]
    }

    #[test]
    fn a_card_the_vault_filed_reads_with_and_without_its_optional_members() {
        for (result, request_id, expires_at_ms) in [
            (r#"{"status":"approval_required"}"#.to_owned(), None, None),
            (
                format!(
                    r#"{{"status":"approval_required","request_id":"{ID}","expires_at_ms":9}}"#
                ),
                Some(ID),
                Some(9),
            ),
            (
                format!(r#"{{"status":"approval_required","request_id":"{ID}"}}"#),
                Some(ID),
                None,
            ),
            (
                r#"{"status":"approval_required","note":"x","later":{"a":[null]}}"#.to_owned(),
                None,
                None,
            ),
        ] {
            for answer in both(&result) {
                let Ok(SecretUseAnswer::Reply(SecretUseReply::CardFiled(card))) = answer else {
                    panic!("{result}")
                };
                assert_eq!(card.request_id.as_deref(), request_id, "{result}");
                assert_eq!(card.expires_at_ms, expires_at_ms, "{result}");
            }
        }
    }

    #[test]
    fn a_mix_of_the_two_card_answers_or_of_a_card_and_a_release_is_refused() {
        for result in [
            r#"{"status":"approval_required","statement_b64url":"eyJ2IjoxfQ"}"#.to_owned(),
            r#"{"status":"approval_required","statement_b64url":null}"#.to_owned(),
            r#"{"status":"approval_required","statement_b64url":"eyJ2IjoxfQ","expires_at_ms":9}"#
                .to_owned(),
            format!(
                r#"{{"status":"approval_required","statement_b64url":"eyJ2IjoxfQ","request_id":"{ID}"}}"#
            ),
            format!(
                r#"{{"status":"approval_required","statement_b64url":"eyJ2IjoxfQ","request_id":"{ID}","expires_at_ms":9,"note":"x"}}"#
            ),
            r#"{"status":"approval_required","request_id":"not-a-ulid"}"#.to_owned(),
            r#"{"status":"approval_required","request_id":null}"#.to_owned(),
            r#"{"status":"approval_required","expires_at_ms":-1}"#.to_owned(),
            r#"{"status":"approval_required","key_b64url":"c2stZXhhbXBsZQ"}"#.to_owned(),
            r#"{"status":"approval_required","kind":"agent_api_key"}"#.to_owned(),
            r#"{"status":"approval_required","value":"x"}"#.to_owned(),
            r#"{"status":"approval_needed"}"#.to_owned(),
        ] {
            for answer in both(&result) {
                assert!(answer.is_err(), "{result}");
            }
        }
        assert!(parse(br#"{"result":{"status":"approval_required"},"later":1}"#).is_err());
    }
}
