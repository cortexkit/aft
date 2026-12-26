//! Committed 1 MiB A13 fixture recipe and pinned checksum.
//!
//! The bytes are generated deterministically at test time so the repository
//! does not carry a binary blob. The speed tests assert the pinned length and
//! SHA-256 digest before they measure, so a changed generator fails there.

use sha2::{Digest, Sha256};

/// Exact fixture size required by A13 / PERFORMANCE METHOD.
pub const FIXTURE_SIZE_BYTES: usize = 1024 * 1024;

/// Pinned SHA-256 (lowercase hex) of [`build_a13_fixture`].
pub const FIXTURE_SHA256_HEX: &str =
    "38c34d93ad6a2080be2f49dfed60acd747278a0a1cf4b81dedda07c512fd1fe6";

/// Content bytes of one LF-terminated fixture line (excluding the terminator).
/// Length is fixed so the generator math stays obvious in review.
const LINE_CONTENT: &[u8] = b"HL-A13-0123456789ABCDEF0123456789ABCDEF0123456789ABCDEFXXXXXXXX";

/// Build the committed 1 MiB A13 fixture.
///
/// Layout: as many 63-byte content + LF records as fit, then a final
/// none-at-EOF padding record of `P` bytes so the buffer is exactly 1 MiB.
pub fn build_a13_fixture() -> Vec<u8> {
    assert_eq!(
        LINE_CONTENT.len(),
        63,
        "fixture line content must stay 63 bytes so each LF record is 64 bytes"
    );
    let mut buf = Vec::with_capacity(FIXTURE_SIZE_BYTES);
    let line_len = LINE_CONTENT.len() + 1;
    while buf.len() + line_len <= FIXTURE_SIZE_BYTES {
        buf.extend_from_slice(LINE_CONTENT);
        buf.push(b'\n');
    }
    let remaining = FIXTURE_SIZE_BYTES - buf.len();
    if remaining > 0 {
        buf.extend(std::iter::repeat(b'P').take(remaining));
    }
    debug_assert_eq!(buf.len(), FIXTURE_SIZE_BYTES);
    buf
}

/// Build a CRLF twin of the LF fixture with the same logical line contents.
///
/// The byte length differs because each terminator is two bytes; Windows CI
/// uses this twin to prove terminator identity participates in tags and
/// rendering without changing the LF fixture's pinned checksum contract.
pub fn build_a13_fixture_crlf() -> Vec<u8> {
    assert_eq!(LINE_CONTENT.len(), 63);
    let lf = build_a13_fixture();
    let mut out = Vec::with_capacity(lf.len() + lf.iter().filter(|&&b| b == b'\n').count());
    let mut index = 0usize;
    while index < lf.len() {
        if lf[index] == b'\n' {
            out.push(b'\r');
            out.push(b'\n');
            index += 1;
            continue;
        }
        // Final none-at-EOF padding stays terminator-free.
        if !lf[index..].contains(&b'\n') {
            out.extend_from_slice(&lf[index..]);
            break;
        }
        out.push(lf[index]);
        index += 1;
    }
    out
}

/// SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
