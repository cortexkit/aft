//! Text can contain a gap after a power loss: the new file length reached
//! disk, but the bytes didn't, and the next writer appended after the gap.

use crate::large_read::Utf8Check;

pub(crate) const MIN_GAP: usize = 16;
// Match the amount of text content_inspector checks for binary data.
const SNIFF_BYTES: usize = 1024;
const REPLACEMENT: Part<'static> = Part::Text("\u{fffd}".as_bytes());

/// The ordinary binary sniff, before allowing any zero runs.
pub fn is_binary_bytes(content: &[u8]) -> bool {
    content_inspector::inspect(content).is_binary()
}

pub enum Part<'a> {
    Text(&'a [u8]),
    Gap(usize),
}

/// A split over text and zero runs, with offsets in the original bytes.
pub fn parts(mut bytes: &[u8]) -> impl Iterator<Item = (usize, Part<'_>)> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let (len, part) = match memchr::memchr(0, bytes) {
            Some(0) => {
                let len = bytes.iter().take_while(|&&byte| byte == 0).count();
                (len, Part::Gap(len))
            }
            at => {
                let len = at.unwrap_or(bytes.len());
                if len == 0 {
                    return None;
                }
                (len, Part::Text(&bytes[..len]))
            }
        };
        let at = offset;
        offset += len;
        bytes = &bytes[len..];
        Some((at, part))
    })
}

/// Classify the original bytes while sending their text and gap lengths to a
/// caller. A run can straddle read buffers; only its length is carried over.
pub struct Check {
    legacy_text: bool,
    sniff: [u8; SNIFF_BYTES],
    sniff_len: usize,
    utf8: Utf8Check,
    bad_utf8: bool,
    short_run: bool,
    pending: usize,
    saw_gaps: bool,
    // At a gap's right edge a code point may have lost its leading bytes.
    after_gap: Option<usize>,
}

impl Check {
    /// Keep a file's original text classification. The second look only
    /// admits files that would previously have been rejected as binary.
    pub fn new(prefix: &[u8]) -> Self {
        Self {
            legacy_text: !is_binary_bytes(prefix),
            sniff: [0; SNIFF_BYTES],
            sniff_len: 0,
            utf8: Utf8Check::default(),
            bad_utf8: false,
            short_run: false,
            pending: 0,
            saw_gaps: false,
            after_gap: None,
        }
    }

    pub fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(Part<'_>)) {
        for (_, part) in parts(bytes) {
            match part {
                Part::Gap(len) => {
                    self.pending += len;
                }
                Part::Text(text) => {
                    self.finish_run(&mut emit);
                    let len = text.len().min(SNIFF_BYTES - self.sniff_len);
                    self.sniff[self.sniff_len..][..len].copy_from_slice(&text[..len]);
                    self.sniff_len += len;
                    self.push_text(text, &mut emit);
                }
            }
        }
    }

    fn push_text(&mut self, mut text: &[u8], emit: &mut impl FnMut(Part<'_>)) {
        if let Some(carried) = self.after_gap {
            let continuation = text.iter().take_while(|&&byte| byte & 0xc0 == 0x80).count();
            let count = carried + continuation;
            self.bad_utf8 |= count > 3;
            if continuation == text.len() {
                self.after_gap = Some(count);
                return;
            }
            self.after_gap = None;
            if count > 0 {
                emit(REPLACEMENT);
            }
            text = &text[continuation..];
        }
        if !self.bad_utf8 {
            self.bad_utf8 = !self
                .utf8
                .feed(text, |text| emit(Part::Text(text.as_bytes())));
        }
    }

    fn finish_run(&mut self, emit: &mut impl FnMut(Part<'_>)) {
        let len = std::mem::take(&mut self.pending);
        if (1..MIN_GAP).contains(&len) {
            self.short_run = true;
            self.push_text(&[0; MIN_GAP - 1][..len], emit);
        } else if len != 0 {
            self.saw_gaps = true;
            // A disk block can end in the middle of a character. Show the
            // surviving fragment without joining it to bytes across the gap.
            if !self.utf8.finish() || self.after_gap.is_some_and(|count| count > 0) {
                emit(REPLACEMENT);
            }
            self.utf8 = Utf8Check::default();
            self.after_gap = Some(0);
            emit(Part::Gap(len));
        }
    }

    /// At EOF every gap length is known. At a scan ceiling, an unfinished
    /// run cannot be displayed, even if it already exceeds the minimum.
    pub fn finish(&mut self, mut emit: impl FnMut(Part<'_>)) {
        self.finish_run(&mut emit);
        if self.after_gap.take().is_some_and(|count| count > 0) {
            emit(REPLACEMENT);
        }
    }

    pub fn has_pending_run(&self) -> bool {
        self.pending != 0
    }

    pub fn legacy_text(&self) -> bool {
        self.legacy_text
    }

    pub fn pending_at_least(&self, len: usize) -> bool {
        self.pending >= len
    }

    pub fn saw_gaps(&self) -> bool {
        self.saw_gaps || self.pending >= MIN_GAP
    }

    pub fn valid_utf8(&self, eof: bool) -> bool {
        !self.bad_utf8 && (!eof || self.pending >= MIN_GAP || self.utf8.finish())
    }

    // Ranged read checks only its sniff and the bytes it scans for the window.
    // Whole and registered reads and grep validate their bounded full input.
    pub fn binary(&self, eof: bool) -> bool {
        !self.legacy_text
            && (self.short_run
                || is_binary_bytes(&self.sniff[..self.sniff_len])
                || !self.valid_utf8(eof)
                || (eof && (self.sniff_len == 0 || (1..MIN_GAP).contains(&self.pending))))
    }
}

pub fn has_gaps(bytes: &[u8]) -> bool {
    parts(bytes).any(|(_, part)| matches!(part, Part::Gap(len) if len >= MIN_GAP))
}

pub(crate) fn match_gap_min(bytes: &[u8]) -> Option<usize> {
    has_gaps(bytes).then_some(MIN_GAP)
}

pub fn binary(bytes: &[u8]) -> bool {
    binary_prefix(bytes, true)
}

pub(crate) fn binary_prefix(bytes: &[u8], eof: bool) -> bool {
    if !is_binary_bytes(bytes) {
        return false;
    }
    let mut check = Check::new(bytes);
    check.push(bytes, |_| {});
    check.binary(eof)
}

pub fn marker(len: usize) -> String {
    let digits = len.to_string();
    let mut mark = String::with_capacity(digits.len() + digits.len() / 3 + 13);
    mark.push('[');
    for (index, digit) in digits.bytes().enumerate() {
        if index != 0 && (digits.len() - index).is_multiple_of(3) {
            mark.push(',');
        }
        mark.push(char::from(digit));
    }
    mark.push_str(" zero bytes]");
    mark
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_gap_binary_check() {
        for len in [15, 16, 1503] {
            let mut bytes = vec![0; len];
            bytes.extend_from_slice("log resumed: trébuchet\n".as_bytes());
            assert_eq!(binary(&bytes), len == 15);
            bytes.extend_from_slice(b"one\0more");
            assert!(binary(&bytes));
        }
        assert!(!binary(b""));
        assert!(binary(&[0; 31]));
        assert!(binary(b"a\0b"));
        let mut formerly_text = vec![b'x'; 2_000];
        formerly_text.extend_from_slice(b"\0text");
        formerly_text.extend([0; 1_500]);
        formerly_text.extend_from_slice(b"more");
        assert!(!binary(&formerly_text));
        assert!(has_gaps(&formerly_text));
        for suffix in [&b"\xff\xfeh\0i\0"[..], b"h\0i\0", b"bad\xff"] {
            let mut bytes = vec![0; 16];
            bytes.extend_from_slice(suffix);
            assert!(binary(&bytes), "accepted {suffix:?}");
        }
        let mut bytes = b"before".to_vec();
        bytes.extend([0; 16]);
        bytes.extend_from_slice(b"after\n");
        bytes.extend([0; 16]);
        bytes.extend_from_slice(b"tail");
        assert!(!binary(&bytes));
        assert_eq!(marker(1503), "[1,503 zero bytes]");
    }

    #[test]
    fn zero_gap_does_not_make_a_text_tarball_text() {
        let mut archive = vec![0; 2048];
        archive[..8].copy_from_slice(b"note.txt");
        archive[100..108].copy_from_slice(b"0000644\0");
        archive[108..116].copy_from_slice(b"0000000\0");
        archive[116..124].copy_from_slice(b"0000000\0");
        archive[124..136].copy_from_slice(b"00000000005\0");
        archive[136..148].copy_from_slice(b"00000000000\0");
        archive[148..156].fill(b' ');
        archive[156] = b'0';
        archive[257..265].copy_from_slice(b"ustar\x0000");
        let checksum: u32 = archive[..512].iter().map(|&byte| u32::from(byte)).sum();
        archive[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        archive[512..517].copy_from_slice(b"text\n");
        assert!(binary(&archive));
    }
}
