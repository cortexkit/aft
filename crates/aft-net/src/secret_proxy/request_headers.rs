//! Request headers that the proxy takes out, because a server that follows them
//! undoes what the proxy checked or hides a key from the masking.
//!
//! The masking reads one response at a time, as text in an encoding that
//! contains ASCII. A client can ask an honest server for a page in another form
//! and put the key together itself, so it must not get to choose that form.

use hyper::header::{Entry, HeaderMap, HeaderValue, ACCEPT};

/// Ask for another character set, or for the difference to an earlier version.
const OTHER_FORM: &[&str] = &["accept-charset", "a-im"];

/// Ask for a part of the page. `Request-Range` is the old name, which Apache
/// still follows. Azure's storage prefers `x-ms-range` to `Range`.
const PART: &[&str] = &["range", "if-range", "request-range", "x-ms-range"];

/// Name another path than the request line, which is the one the vault allowed.
const OTHER_PATH: &[&str] = &["x-original-url", "x-rewrite-url"];

/// Runs for every request, also before the command's first key: a client can
/// send the headers, hold the body back until another request has carried the
/// key, and only then let the server answer.
pub(super) fn drop_other_forms(headers: &mut HeaderMap) {
    remove(headers, OTHER_FORM);
    if let Entry::Occupied(mut accept) = headers.entry(ACCEPT) {
        for value in accept.iter_mut() {
            let clean = without_charset(value.as_bytes());
            if clean.len() < value.len() {
                // What is left of a valid value is valid too.
                *value = HeaderValue::from_bytes(&clean).unwrap_or(HeaderValue::from_static("*/*"));
            }
        }
    }
}

/// Runs once the command holds a key, so that until then a download can go on
/// where it stopped. A partial answer that comes later is refused.
pub(super) fn drop_parts(headers: &mut HeaderMap) {
    remove(headers, PART);
}

/// Runs for a request that carries a key.
pub(super) fn drop_other_paths(headers: &mut HeaderMap) {
    remove(headers, OTHER_PATH);
}

/// Many servers give programs `X_Name` and `X-Name` as the same variable, so
/// both spellings go.
fn remove(headers: &mut HeaderMap, names: &[&str]) {
    let found: Vec<_> = headers
        .keys()
        .filter(|name| names.contains(&name.as_str().replace('_', "-").as_str()))
        .cloned()
        .collect();
    for name in found {
        headers.remove(name);
    }
}

/// An `Accept` value without its `charset` parameters. Clients often send
/// `application/json; charset=utf-8`, so the media types must stay. It ignores
/// quotes, because servers don't agree on where a quoted text ends.
fn without_charset(value: &[u8]) -> Vec<u8> {
    let mut clean = Vec::with_capacity(value.len());
    let mut start = 0;
    while start < value.len() {
        let end = value[start + 1..]
            .iter()
            .position(|byte| matches!(byte, b';' | b','))
            .map_or(value.len(), |length| start + 1 + length);
        let piece = &value[start..end];
        let name = piece[1..]
            .split(|byte| matches!(byte, b'=' | b'*'))
            .next()
            .unwrap_or_default()
            .trim_ascii();
        if piece[0] != b';' || !name.eq_ignore_ascii_case(b"charset") {
            clean.extend_from_slice(piece);
        }
        start = end;
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_loses_only_its_charset() {
        for (sent, kept) in [
            ("application/json", "application/json"),
            ("application/json; charset=utf-16", "application/json"),
            (
                "text/html ;q=0.9; CharSet = \"utf-16\" ;level=1, */*;charset*=utf-16;q=0.1",
                "text/html ;q=0.9;level=1, */*;q=0.1",
            ),
            ("a/b;x=\";charset=utf-16", "a/b;x=\""),
            ("a/charset, a/b;charsets=1", "a/charset, a/b;charsets=1"),
            ("", ""),
        ] {
            assert_eq!(without_charset(sent.as_bytes()), kept.as_bytes(), "{sent}");
        }
    }

    #[test]
    fn both_spellings_of_a_name_go_and_others_stay() {
        let mut headers = HeaderMap::new();
        for name in ["x-original-url", "x_rewrite_url", "x-original-host"] {
            headers.append(name, HeaderValue::from_static("/admin"));
        }
        drop_other_paths(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key("x-original-host"));
    }
}
