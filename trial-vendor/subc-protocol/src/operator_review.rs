//! Operator review validation and canonical transport.

use std::fmt;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use crate::manifest::is_display_safe_char;

/// HELLO_ACK capability required before a module sends an operator review.
pub const OPERATOR_CONFIRM_REVIEW_CAPABILITY: &str = "operator.confirm.review/v1";
pub const OPERATOR_REVIEW_FORMAT: &str = "operator-review/v1";
pub const MAX_CANONICAL_REVIEW_BYTES: usize = 65_536;
pub const MAX_ENCODED_REVIEW_BYTES: usize = 87_382;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorReview {
    pub format: String,
    pub title: String,
    pub sections: Vec<OperatorReviewSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorReviewSection {
    pub heading: String,
    pub entries: Vec<OperatorReviewEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorReviewEntry {
    pub label: String,
    #[serde(
        default,
        deserialize_with = "present_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<String>,
}

fn present_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

/// Detail for an `operator_review_invalid` refusal. The path uses only schema
/// field names and array indexes, never submitted keys or values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorReviewInvalid {
    pub reason: OperatorReviewInvalidReason,
    pub path: String,
}

impl fmt::Display for OperatorReviewInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "operator review {:?} at {}", self.reason, self.path)
    }
}

impl std::error::Error for OperatorReviewInvalid {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OperatorReviewInvalidReason {
    TypeInvalid,
    UnknownMember,
    Format,
    SummaryMismatch,
    NoSections,
    TooManySections,
    TooManyEntries,
    TextInvalid,
    TextTooLong,
    TooLarge,
}

use OperatorReviewInvalidReason as Reason;

fn invalid(reason: Reason, path: impl Into<String>) -> OperatorReviewInvalid {
    OperatorReviewInvalid {
        reason,
        path: path.into(),
    }
}

impl OperatorReview {
    pub fn new(title: impl Into<String>, sections: Vec<OperatorReviewSection>) -> Self {
        Self {
            format: OPERATOR_REVIEW_FORMAT.into(),
            title: title.into(),
            sections,
        }
    }

    /// Validate only the JSON shape, before validating format or summary.
    /// An absent review is handled by the enclosing request, not by this parser.
    pub fn parse_shape(value: Value) -> Result<Self, OperatorReviewInvalid> {
        let mut object = object(value, "review", &["format", "title", "sections"])?;
        Ok(Self {
            format: required_string(&mut object, "format", "review.format")?,
            title: required_string(&mut object, "title", "review.title")?,
            sections: array(&mut object, "sections", "review.sections")?
                .into_iter()
                .enumerate()
                .map(|(index, section)| {
                    parse_section(section, &format!("review.sections[{index}]"))
                })
                .collect::<Result<_, _>>()?,
        })
    }

    /// Check after shape, before applying the existing summary rules.
    pub fn validate_format(&self) -> Result<(), OperatorReviewInvalid> {
        if self.format != OPERATOR_REVIEW_FORMAT {
            return Err(invalid(Reason::Format, "review.format"));
        }
        Ok(())
    }

    /// Check after applying the existing summary rules: match the title, then
    /// check counts, then check each string in document order.
    pub fn validate_content(&self, summary: &str) -> Result<(), OperatorReviewInvalid> {
        if self.title != summary {
            return Err(invalid(Reason::SummaryMismatch, "review.title"));
        }
        if self.sections.is_empty() {
            return Err(invalid(Reason::NoSections, "review.sections"));
        }
        if self.sections.len() > 64 {
            return Err(invalid(Reason::TooManySections, "review.sections"));
        }
        let mut entries = 0;
        for (index, section) in self.sections.iter().enumerate() {
            if section.entries.len() > 1_000 {
                return Err(invalid(
                    Reason::TooManyEntries,
                    format!("review.sections[{index}].entries"),
                ));
            }
            entries += section.entries.len();
        }
        if entries > 4_096 {
            return Err(invalid(Reason::TooManyEntries, "review.sections"));
        }

        check_text(&self.title, self.title.chars().count(), 200, "review.title")?;
        for (i, section) in self.sections.iter().enumerate() {
            check_text(
                &section.heading,
                section.heading.chars().count(),
                200,
                &format!("review.sections[{i}].heading"),
            )?;
            for (j, entry) in section.entries.iter().enumerate() {
                let path = format!("review.sections[{i}].entries[{j}]");
                check_text(
                    &entry.label,
                    entry.label.len(),
                    1_024,
                    &format!("{path}.label"),
                )?;
                if let Some(detail) = &entry.detail {
                    check_text(detail, detail.len(), 1_024, &format!("{path}.detail"))?;
                }
            }
        }
        Ok(())
    }
}

fn object(
    value: Value,
    path: &str,
    members: &[&str],
) -> Result<Map<String, Value>, OperatorReviewInvalid> {
    let Value::Object(object) = value else {
        return Err(invalid(Reason::TypeInvalid, path));
    };
    if object.keys().any(|key| !members.contains(&key.as_str())) {
        return Err(invalid(Reason::UnknownMember, path));
    }
    Ok(object)
}

fn required_string(
    object: &mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<String, OperatorReviewInvalid> {
    match object.remove(key) {
        Some(Value::String(value)) => Ok(value),
        _ => Err(invalid(Reason::TypeInvalid, path)),
    }
}

fn array(
    object: &mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Vec<Value>, OperatorReviewInvalid> {
    match object.remove(key) {
        Some(Value::Array(value)) => Ok(value),
        _ => Err(invalid(Reason::TypeInvalid, path)),
    }
}

fn parse_section(value: Value, path: &str) -> Result<OperatorReviewSection, OperatorReviewInvalid> {
    let mut section = object(value, path, &["heading", "entries"])?;
    Ok(OperatorReviewSection {
        heading: required_string(&mut section, "heading", &format!("{path}.heading"))?,
        entries: array(&mut section, "entries", &format!("{path}.entries"))?
            .into_iter()
            .enumerate()
            .map(|(index, entry)| parse_entry(entry, &format!("{path}.entries[{index}]")))
            .collect::<Result<_, _>>()?,
    })
}

fn parse_entry(value: Value, path: &str) -> Result<OperatorReviewEntry, OperatorReviewInvalid> {
    let mut entry = object(value, path, &["label", "detail"])?;
    Ok(OperatorReviewEntry {
        label: required_string(&mut entry, "label", &format!("{path}.label"))?,
        detail: entry
            .contains_key("detail")
            .then(|| required_string(&mut entry, "detail", &format!("{path}.detail")))
            .transpose()?,
    })
}

fn check_text(text: &str, len: usize, max: usize, path: &str) -> Result<(), OperatorReviewInvalid> {
    if text.is_empty() || text.trim() != text || !text.chars().all(is_display_safe_char) {
        return Err(invalid(Reason::TextInvalid, path));
    }
    if len > max {
        return Err(invalid(Reason::TextTooLong, path));
    }
    Ok(())
}

/// The values frozen into a review at admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorReviewHeader {
    format: CanonicalFormat,
    pub computer_name: String,
    pub asked_by: String,
    pub opened_by: String,
    pub request_id: String,
    pub expires_at_ms: u64,
    pub summary: String,
    pub review: OperatorReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum CanonicalFormat {
    #[serde(rename = "operator-review-canonical/v1")]
    V1,
}

impl OperatorReviewHeader {
    pub fn new(
        computer_name: String,
        asked_by: String,
        opened_by: String,
        request_id: String,
        expires_at_ms: u64,
        summary: String,
        review: OperatorReview,
    ) -> Self {
        Self {
            format: CanonicalFormat::V1,
            computer_name,
            asked_by,
            opened_by,
            request_id,
            expires_at_ms,
            summary,
            review,
        }
    }

    /// Encode a validated review after admission limits have been checked.
    pub fn freeze(&self) -> Result<CanonicalOperatorReview, CanonicalReviewError> {
        let bytes = self.canonical_bytes()?;
        let digest = digest(&bytes);
        Ok(CanonicalOperatorReview { bytes, digest })
    }

    fn canonical_bytes(&self) -> Result<Vec<u8>, CanonicalReviewError> {
        let value = serde_json::to_value(self).map_err(|_| CanonicalReviewError::Encoding)?;
        let bytes =
            subc_config::canonical_json(&value).map_err(|_| CanonicalReviewError::Encoding)?;
        if bytes.len() > MAX_CANONICAL_REVIEW_BYTES {
            return Err(CanonicalReviewError::Invalid(invalid(
                Reason::TooLarge,
                "review",
            )));
        }
        Ok(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CanonicalReviewError {
    Invalid(OperatorReviewInvalid),
    Encoding,
}

impl fmt::Display for CanonicalReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(f),
            Self::Encoding => f.write_str("cannot encode canonical operator review"),
        }
    }
}

impl std::error::Error for CanonicalReviewError {}

/// RFC 8785 bytes and their SHA-256 digest. The bytes contain private review text.
#[derive(Clone, PartialEq, Eq)]
pub struct CanonicalOperatorReview {
    bytes: Vec<u8>,
    digest: String,
}

impl fmt::Debug for CanonicalOperatorReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalOperatorReview")
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

impl CanonicalOperatorReview {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.bytes)
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn check_code(&self) -> String {
        format!("{}-{}", &self.digest[..3], &self.digest[3..6]).to_ascii_uppercase()
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Receiver failures deliberately carry no submitted text or decoder errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerifyOperatorReviewError {
    Encoding,
    TooLarge,
    DigestMismatch,
    CanonicalBody,
    FrameMismatch,
}

impl fmt::Display for VerifyOperatorReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot verify canonical operator review: {self:?}")
    }
}

impl std::error::Error for VerifyOperatorReviewError {}

/// Verify unpadded base64url, the digest, canonical JSON and the header's
/// binding to the carrying frame before giving a review to a display surface.
pub fn verify_canonical_review(
    encoded: &str,
    review_digest: &str,
    request_id: &str,
    expires_at_ms: u64,
    summary: &str,
) -> Result<OperatorReviewHeader, VerifyOperatorReviewError> {
    use VerifyOperatorReviewError as Error;

    if encoded.len() > MAX_ENCODED_REVIEW_BYTES {
        return Err(Error::TooLarge);
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| Error::Encoding)?;
    if bytes.len() > MAX_CANONICAL_REVIEW_BYTES {
        return Err(Error::TooLarge);
    }
    if digest(&bytes) != review_digest {
        return Err(Error::DigestMismatch);
    }
    let header: OperatorReviewHeader =
        serde_json::from_slice(&bytes).map_err(|_| Error::CanonicalBody)?;
    header
        .review
        .validate_format()
        .map_err(|_| Error::CanonicalBody)?;
    header
        .review
        .validate_content(&header.summary)
        .map_err(|_| Error::CanonicalBody)?;
    if header.canonical_bytes().map_err(|_| Error::CanonicalBody)? != bytes {
        return Err(Error::CanonicalBody);
    }
    if header.request_id != request_id
        || header.expires_at_ms != expires_at_ms
        || header.summary != summary
    {
        return Err(Error::FrameMismatch);
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AnyDevicePresenceRequest, OperatorConfirmReply, OperatorConfirmRequest,
        OperatorReviewAnsweredOn, OperatorReviewReadyReply, PresenceRequest, PresenceReviewAnswer,
        PresenceReviewOutcome, PRESENCE_REQUEST_REVIEW_CAPABILITY,
    };
    use serde_json::json;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const DEADLINE: u64 = 1_796_688_000_000;
    const TITLE: &str = "Review €";
    const DIGEST: &str = "5edafb0c64c3e8dc0d7e4cb20b4bafa0d60dc3862d5df7db1c9cf2d6285480b4";
    const CANONICAL: &str = concat!(
        r#"{"asked_by":"Example module","computer_name":"Test Mac","expires_at_ms":1796688000000,"format":"operator-review-canonical/v1","opened_by":"Example app","request_id":"0123456789abcdef0123456789abcdef","review":{"#,
        r#""format":"operator-review/v1","sections":[{"entries":[{"detail":"A/B","label":"Turn on \"Example\""}],"heading":"Abilities"}],"title":"Review €"},"summary":"Review €"}"#,
    );

    fn review_value() -> Value {
        json!({
            "format": "operator-review/v1",
            "title": TITLE,
            "sections": [{"heading": "Abilities", "entries": [{"label": "Turn on \"Example\"", "detail": "A/B"}]}]
        })
    }

    fn header() -> OperatorReviewHeader {
        OperatorReviewHeader::new(
            "Test Mac".into(),
            "Example module".into(),
            "Example app".into(),
            ID.into(),
            DEADLINE,
            TITLE.into(),
            OperatorReview::parse_shape(review_value()).unwrap(),
        )
    }

    #[test]
    fn operator_review_shape_paths_do_not_expose_members_or_values() {
        let sentinel = "PRIVATE_SENTINEL";
        for (pointer, value, reason, path) in [
            ("", Value::Null, Reason::TypeInvalid, "review"),
            ("", json!(sentinel), Reason::TypeInvalid, "review"),
            (
                "/format",
                json!([sentinel]),
                Reason::TypeInvalid,
                "review.format",
            ),
            ("/title", Value::Null, Reason::TypeInvalid, "review.title"),
            (
                "/sections",
                json!(sentinel),
                Reason::TypeInvalid,
                "review.sections",
            ),
            (
                "/sections/0",
                Value::Null,
                Reason::TypeInvalid,
                "review.sections[0]",
            ),
            (
                "/sections/0/heading",
                json!(false),
                Reason::TypeInvalid,
                "review.sections[0].heading",
            ),
            (
                "/sections/0/entries",
                Value::Null,
                Reason::TypeInvalid,
                "review.sections[0].entries",
            ),
            (
                "/sections/0/entries/0",
                Value::Null,
                Reason::TypeInvalid,
                "review.sections[0].entries[0]",
            ),
            (
                "/sections/0/entries/0/label",
                json!([sentinel]),
                Reason::TypeInvalid,
                "review.sections[0].entries[0].label",
            ),
            (
                "/sections/0/entries/0/detail",
                Value::Null,
                Reason::TypeInvalid,
                "review.sections[0].entries[0].detail",
            ),
        ] {
            let mut input = review_value();
            *input.pointer_mut(pointer).unwrap() = value;
            let refusal = OperatorReview::parse_shape(input).unwrap_err();
            assert_eq!(refusal, invalid(reason, path));
            assert!(!serde_json::to_string(&refusal).unwrap().contains(sentinel));
        }

        for (pointer, path) in [
            ("", "review"),
            ("/sections/0", "review.sections[0]"),
            ("/sections/0/entries/0", "review.sections[0].entries[0]"),
        ] {
            let mut input = review_value();
            input.pointer_mut(pointer).unwrap()[sentinel] = json!(sentinel);
            let refusal = OperatorReview::parse_shape(input).unwrap_err();
            assert_eq!(
                serde_json::to_value(&refusal).unwrap(),
                json!({"reason":"unknown_member","path":path})
            );
            assert!(!refusal.to_string().contains(sentinel));
        }

        let mut input = review_value();
        input.as_object_mut().unwrap().remove("sections");
        assert_eq!(
            OperatorReview::parse_shape(input).unwrap_err(),
            invalid(Reason::TypeInvalid, "review.sections")
        );

        let mut input = review_value();
        input["format"] = json!(sentinel);
        input["sections"][0]["entries"][0]["detail"] = Value::Null;
        assert_eq!(
            OperatorReview::parse_shape(input.clone())
                .unwrap_err()
                .reason,
            Reason::TypeInvalid
        );
        input["sections"][0]["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("detail");
        let review = OperatorReview::parse_shape(input).unwrap();
        assert_eq!(review.sections[0].entries[0].detail, None);
        assert_eq!(
            review.validate_format().unwrap_err(),
            invalid(Reason::Format, "review.format")
        );
    }

    #[test]
    fn operator_review_counts_precede_text_in_validation() {
        let mut review = header().review;
        review.sections.clear();
        assert_eq!(
            review.validate_content("Different").unwrap_err(),
            invalid(Reason::SummaryMismatch, "review.title")
        );
        assert_eq!(
            review.validate_content(TITLE).unwrap_err(),
            invalid(Reason::NoSections, "review.sections")
        );
        let mut section = OperatorReviewSection {
            heading: "".into(),
            entries: vec![],
        };
        review.sections = vec![section.clone(); 65];
        assert_eq!(
            review.validate_content(TITLE).unwrap_err(),
            invalid(Reason::TooManySections, "review.sections")
        );

        let entry = OperatorReviewEntry {
            label: "Action".into(),
            detail: None,
        };
        section.entries = vec![entry; 1_001];
        review.sections = vec![section.clone()];
        assert_eq!(
            review.validate_content(TITLE).unwrap_err(),
            invalid(Reason::TooManyEntries, "review.sections[0].entries")
        );
        section.entries.pop();
        review.sections = vec![section; 5];
        review.sections[4].entries.truncate(97);
        assert_eq!(
            review.validate_content(TITLE).unwrap_err(),
            invalid(Reason::TooManyEntries, "review.sections")
        );
        review.sections[4].entries.pop();
        for section in &mut review.sections {
            section.heading = "Example".into();
        }
        review.sections.resize_with(64, || OperatorReviewSection {
            heading: "Turned off".into(),
            entries: vec![],
        });
        assert_eq!(review.validate_content(TITLE), Ok(()));
    }

    #[test]
    fn operator_review_text_order_and_length_units() {
        let mut review = header().review;
        let title = "🌕".repeat(200);
        review.title = title.clone();
        review.sections[0].heading = "界".repeat(200);
        review.sections[0].entries[0].label = "🌕".repeat(256);
        review.sections[0].entries[0].detail = Some("é".repeat(512));
        assert_eq!(review.validate_content(&title), Ok(()));

        review.sections[0].entries[0].detail = Some("".into());
        review.sections[0].entries[0].label.push('x');
        review.sections[0].heading.push('界');
        review.title.push('🌕');
        assert_eq!(
            review.validate_content(&review.title).unwrap_err(),
            invalid(Reason::TextTooLong, "review.title")
        );
        review.title.pop();
        assert_eq!(
            review.validate_content(&title).unwrap_err(),
            invalid(Reason::TextTooLong, "review.sections[0].heading")
        );
        review.sections[0].heading.pop();
        assert_eq!(
            review.validate_content(&title).unwrap_err(),
            invalid(Reason::TextTooLong, "review.sections[0].entries[0].label")
        );
        review.sections[0].entries[0].label.pop();
        assert_eq!(
            review.validate_content(&title).unwrap_err(),
            invalid(Reason::TextInvalid, "review.sections[0].entries[0].detail")
        );

        for detail in [
            " leading",
            "trailing\u{00a0}",
            "a\nb",
            "a\u{202e}b",
            "a\u{2028}b",
            "a\u{2029}b",
        ] {
            review.sections[0].entries[0].detail = Some(detail.into());
            assert_eq!(
                review.validate_content(&title).unwrap_err().reason,
                Reason::TextInvalid
            );
        }
        review.sections[0].entries[0].detail = Some(format!("{}x", "é".repeat(512)));
        assert_eq!(
            review.validate_content(&title).unwrap_err().reason,
            Reason::TextTooLong
        );
        review.sections[0].entries[0].detail = None;
        assert_eq!(review.validate_content(&title), Ok(()));
    }

    #[test]
    fn operator_review_jcs_bytes_digest_and_code() {
        let mut header = header();
        let frozen = header.freeze().unwrap();
        assert_eq!(frozen.bytes(), CANONICAL.as_bytes());
        assert_eq!(frozen.digest(), DIGEST);
        assert_eq!(frozen.check_code(), "5ED-AFB");
        assert_eq!(
            verify_canonical_review(&frozen.encode(), DIGEST, ID, DEADLINE, TITLE),
            Ok(header.clone())
        );

        header.review.sections[0].entries[0].detail = Some("Other".into());
        let frozen = header.freeze().unwrap();
        assert_eq!(
            frozen.digest(),
            "282c92ee59c069f4d94f7593b9a358c001bb88ac079dd780e518648896d02f94"
        );
        assert_eq!(frozen.check_code(), "282-C92");
    }

    #[test]
    fn operator_review_canonical_size_includes_header() {
        let mut header = header();
        let entries = &mut header.review.sections[0].entries;
        *entries = vec![
            OperatorReviewEntry {
                label: "x".repeat(1_024),
                detail: None
            };
            62
        ];
        entries.push(OperatorReviewEntry {
            label: "x".repeat(895),
            detail: None,
        });
        let frozen = header.freeze().unwrap();
        assert_eq!(frozen.bytes().len(), 65_536);
        assert_eq!(frozen.encode().len(), 87_382);
        assert_eq!(
            frozen.digest(),
            "479fa66acb211647fc9adbdf3a3b6995f97855730f98b4de162c212a3f8fcd74"
        );
        assert!(
            verify_canonical_review(&frozen.encode(), frozen.digest(), ID, DEADLINE, TITLE).is_ok()
        );
        header.review.sections[0].entries[62].label.push('x');
        assert_eq!(
            header.freeze().unwrap_err(),
            CanonicalReviewError::Invalid(invalid(Reason::TooLarge, "review"))
        );
        assert_eq!(
            verify_canonical_review(&"A".repeat(87_383), DIGEST, ID, DEADLINE, TITLE),
            Err(VerifyOperatorReviewError::TooLarge)
        );
    }

    #[test]
    fn operator_review_receiver_rejects_bad_encoding_and_body() {
        use VerifyOperatorReviewError as Error;
        let encoded = URL_SAFE_NO_PAD.encode(CANONICAL);
        for bad in [format!("{encoded}="), format!("/{encoded}"), "YR".into()] {
            assert_eq!(
                verify_canonical_review(&bad, DIGEST, ID, DEADLINE, TITLE),
                Err(Error::Encoding)
            );
        }
        assert_eq!(
            verify_canonical_review(&encoded, &DIGEST.to_uppercase(), ID, DEADLINE, TITLE),
            Err(Error::DigestMismatch)
        );

        for body in [
            "{".into(),
            format!(" {{}} {CANONICAL}"),
            format!(" {CANONICAL}"),
            CANONICAL.replace("\"computer_name\":", "\"private_key\":"),
            CANONICAL.replace("\"detail\":\"A/B\"", "\"detail\":null"),
            CANONICAL.replace("\"detail\":\"A/B\"", "\"detail\":\"\""),
            CANONICAL.replace(
                "\"detail\":\"A/B\"",
                "\"detail\":\"first\",\"detail\":\"second\"",
            ),
            CANONICAL.replace(
                "operator-review-canonical/v1",
                "operator-review-canonical/v2",
            ),
            CANONICAL.replace("operator-review/v1", "operator-review/v2"),
        ] {
            assert_eq!(
                verify_canonical_review(
                    &URL_SAFE_NO_PAD.encode(&body),
                    &digest(body.as_bytes()),
                    ID,
                    DEADLINE,
                    TITLE
                ),
                Err(Error::CanonicalBody),
            );
        }
    }

    #[test]
    fn operator_review_receiver_requires_all_frame_bindings() {
        let encoded = URL_SAFE_NO_PAD.encode(CANONICAL);
        for (id, deadline, summary) in [
            ("other", DEADLINE, TITLE),
            (ID, DEADLINE + 1, TITLE),
            (ID, DEADLINE, "other"),
        ] {
            assert_eq!(
                verify_canonical_review(&encoded, DIGEST, id, deadline, summary).err(),
                Some(VerifyOperatorReviewError::FrameMismatch)
            );
        }
    }

    #[test]
    fn operator_review_requests_preserve_absent_null_and_malformed_shapes() {
        assert_eq!(
            OPERATOR_CONFIRM_REVIEW_CAPABILITY,
            "operator.confirm.review/v1"
        );
        let legacy = OperatorConfirmRequest::new(TITLE, 3, 1);
        let mut wire =
            json!({"op":"operator.confirm","summary":TITLE,"route_channel":3,"route_epoch":1});
        assert_eq!(serde_json::to_value(&legacy).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<OperatorConfirmRequest>(wire.clone())
                .unwrap()
                .review,
            None
        );

        for value in [Value::Null, json!(["not a review"]), review_value()] {
            wire["review"] = value.clone();
            let request: OperatorConfirmRequest = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(request.review, Some(value));
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        }
        assert_eq!(
            serde_json::to_value(legacy.with_review(header().review)).unwrap(),
            wire
        );
    }

    #[test]
    fn operator_review_presence_request_shapes_are_additive() {
        assert_eq!(
            PRESENCE_REQUEST_REVIEW_CAPABILITY,
            "presence-request-review/v1"
        );
        let encoded = URL_SAFE_NO_PAD.encode(CANONICAL);
        let local = AnyDevicePresenceRequest::new(
            ID.into(),
            "Test Mac".into(),
            TITLE.into(),
            "Example module".into(),
            DEADLINE,
        );
        let single = PresenceRequest::new(
            ID.into(),
            ID.into(),
            TITLE.into(),
            "Example module".into(),
            DEADLINE,
        );
        let mut local_wire = json!({
            "op":"presence.request","any_device":true,"request_id":ID,
            "computer_name":"Test Mac","summary":TITLE,"asked_by":"Example module","expires_at_ms":DEADLINE
        });
        let mut single_wire = json!({
            "op":"presence.request","request_id":ID,"device":ID,
            "summary":TITLE,"asked_by":"Example module","expires_at_ms":DEADLINE
        });
        assert_eq!(serde_json::to_value(&local).unwrap(), local_wire);
        assert_eq!(serde_json::to_value(&single).unwrap(), single_wire);

        for wire in [&mut local_wire, &mut single_wire] {
            wire["review"] = json!(encoded);
            wire["review_digest"] = json!(DIGEST);
        }
        local_wire["opened_by"] = json!("Alfonso Desktop");
        single_wire["computer_name"] = json!("Test Mac");
        single_wire["opened_by"] = json!("your paired phone");
        let local = local.with_review(encoded.clone(), DIGEST.into(), "Alfonso Desktop".into());
        let single = single.with_review(
            encoded,
            DIGEST.into(),
            "Test Mac".into(),
            "your paired phone".into(),
        );
        assert_eq!(serde_json::to_value(&local).unwrap(), local_wire);
        assert_eq!(serde_json::to_value(&single).unwrap(), single_wire);
        assert_eq!(
            serde_json::from_value::<AnyDevicePresenceRequest>(local_wire).unwrap(),
            local
        );
        assert_eq!(
            serde_json::from_value::<PresenceRequest>(single_wire).unwrap(),
            single
        );
    }

    #[test]
    fn operator_review_presence_answers_require_the_fields_for_the_outcome() {
        let common = json!({"op":"presence.review_answer","request_id":ID,"review_digest":DIGEST});
        for (outcome, tag, field, value, forbidden) in [
            (
                PresenceReviewOutcome::Verified { device: ID.into() },
                "verified",
                "device",
                ID,
                "reason",
            ),
            (
                PresenceReviewOutcome::Declined { device: ID.into() },
                "declined",
                "device",
                ID,
                "reason",
            ),
            (
                PresenceReviewOutcome::Unavailable {
                    reason: "not_connected".into(),
                },
                "unavailable",
                "reason",
                "not_connected",
                "device",
            ),
        ] {
            let mut wire = common.clone();
            wire["outcome"] = json!(tag);
            let answer = PresenceReviewAnswer::new(ID.into(), DIGEST.into(), outcome);
            assert!(serde_json::from_value::<PresenceReviewAnswer>(wire.clone()).is_err());
            wire[field] = json!(value);
            assert_eq!(serde_json::to_value(&answer).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<PresenceReviewAnswer>(wire.clone()).unwrap(),
                answer
            );
            wire[forbidden] = json!(ID);
            assert!(serde_json::from_value::<PresenceReviewAnswer>(wire.clone()).is_err());
            wire[forbidden] = Value::Null;
            assert!(serde_json::from_value::<PresenceReviewAnswer>(wire).is_err());
        }

        let mut wire = common;
        wire["outcome"] = json!("verified");
        for invalid_device in [ID.to_uppercase(), "not-a-fingerprint".into()] {
            wire["device"] = json!(invalid_device);
            assert!(serde_json::from_value::<PresenceReviewAnswer>(wire.clone()).is_err());
        }
        wire["device"] = json!(ID);
        wire["op"] = json!("presence.request");
        assert!(serde_json::from_value::<PresenceReviewAnswer>(wire).is_err());
    }

    #[test]
    fn operator_review_confirmed_and_ready_wire_shapes() {
        let basic = json!({"op":"operator.confirm","outcome":"confirmed"});
        assert_eq!(
            serde_json::to_value(OperatorConfirmReply::confirmed()).unwrap(),
            basic
        );
        for (answered_on, tag, device) in [
            (OperatorReviewAnsweredOn::Desktop, "desktop", None),
            (
                OperatorReviewAnsweredOn::PairedDevice,
                "paired_device",
                Some(ID),
            ),
            (
                OperatorReviewAnsweredOn::ThisDevice,
                "this_device",
                Some(ID),
            ),
        ] {
            let reply = OperatorConfirmReply::confirmed_review(
                ID.into(),
                DIGEST.into(),
                answered_on,
                device.map(str::to_owned),
            );
            let mut wire = basic.clone();
            wire["request_id"] = json!(ID);
            wire["review_digest"] = json!(DIGEST);
            wire["answered_on"] = json!(tag);
            if let Some(device) = device {
                wire["device"] = json!(device);
            }
            assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<OperatorConfirmReply>(wire).unwrap(),
                reply
            );
        }
        let ready = OperatorReviewReadyReply::new(true, false);
        let wire = json!({"op":"operator.review_ready","desktop":true,"paired_devices":false});
        assert_eq!(serde_json::to_value(&ready).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<OperatorReviewReadyReply>(wire).unwrap(),
            ready
        );
    }
}
