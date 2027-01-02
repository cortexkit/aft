//! Remove the cmd.exe gate's output before it reaches the PTY capture.

use std::borrow::Cow;

// ConPTY emits these controls while opening the console for the cmd gate.
const STARTUP_CONTROLS: &[&[u8]] = &[
    b"\x1b[6n",
    b"\x1b[?9001h",
    b"\x1b[?1004h",
    b"\x1b[m",
    b"\x1b[0m",
    b"\x1b[?25h",
];

// Buffer at most one possible title sequence, not an arbitrary unterminated control sequence.
const MAX_TITLE_BYTES: usize = 1024;

pub(super) struct StartupFilter {
    echo: Option<[Vec<u8>; 2]>,
    held: Vec<u8>,
    started: bool,
}

impl StartupFilter {
    pub(super) fn new(token: &str) -> Self {
        Self {
            echo: Some([
                format!("{token}\r\n").into_bytes(),
                format!("{token}\n").into_bytes(),
            ]),
            held: Vec::new(),
            started: false,
        }
    }

    pub(super) fn filter<'a>(&mut self, chunk: &'a [u8]) -> Cow<'a, [u8]> {
        if self.started {
            return Cow::Borrowed(chunk);
        }
        self.held.extend_from_slice(chunk);
        let mut offset = 0;
        while let Some(bytes) = self.held.get(offset..).filter(|bytes| !bytes.is_empty()) {
            if let Some(echo) = self.echo.as_ref() {
                if let Some(line) = echo.iter().find(|line| bytes.starts_with(line)) {
                    offset += line.len();
                    self.echo = None;
                    continue;
                }
                if let Some(control) = STARTUP_CONTROLS.iter().find(|code| bytes.starts_with(code))
                {
                    offset += control.len();
                    continue;
                }
                if echo.iter().any(|line| line.starts_with(bytes))
                    || STARTUP_CONTROLS.iter().any(|code| code.starts_with(bytes))
                {
                    break;
                }
            }
            let title = match self.echo {
                Some(_) => cmd_title(bytes),
                None => late_title(bytes),
            };
            match title {
                Title::Cmd(len) => offset += len,
                Title::Incomplete => break,
                Title::Other => {
                    self.started = true;
                    let mut held = std::mem::take(&mut self.held);
                    drop(held.drain(..offset));
                    return Cow::Owned(held);
                }
            }
        }
        drop(self.held.drain(..offset));
        Cow::Borrowed(&[])
    }

    pub(super) fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

enum Title {
    Cmd(usize),
    Incomplete,
    Other,
}

/// The console can send the gate's title, and a control before it, only after
/// the gate's echo. The command may begin with the same control, so that
/// belongs to the gate only if the gate's title follows.
fn late_title(bytes: &[u8]) -> Title {
    let mut controls = 0;
    for _ in STARTUP_CONTROLS {
        let rest = &bytes[controls..];
        match STARTUP_CONTROLS.iter().find(|code| rest.starts_with(code)) {
            Some(control) => controls += control.len(),
            None => break,
        }
    }
    let rest = &bytes[controls..];
    if STARTUP_CONTROLS.iter().any(|code| code.starts_with(rest)) {
        return Title::Incomplete;
    }
    match cmd_title(rest) {
        Title::Cmd(len) => Title::Cmd(controls + len),
        title => title,
    }
}

fn cmd_title(bytes: &[u8]) -> Title {
    const PREFIXES: &[&[u8]] = &[b"\x1b]0;", b"\x1b]2;"];
    let Some(prefix) = PREFIXES.iter().find(|prefix| bytes.starts_with(prefix)) else {
        return if PREFIXES.iter().any(|prefix| prefix.starts_with(bytes)) {
            Title::Incomplete
        } else {
            Title::Other
        };
    };
    let body = &bytes[prefix.len()..];
    let bounded = body.get(..MAX_TITLE_BYTES).unwrap_or(body);
    for (i, &byte) in bounded.iter().enumerate() {
        let terminator = match byte {
            b'\x07' => 1,
            b'\x1b' if body.get(i + 1) == Some(&b'\\') => 2,
            b'\x1b' if i + 1 == body.len() => return Title::Incomplete,
            0..=31 => return Title::Other,
            _ => continue,
        };
        return if body[..i]
            .rsplit(|&b| matches!(b, b'\\' | b'/'))
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(b"cmd.exe"))
        {
            Title::Cmd(prefix.len() + i + terminator)
        } else {
            Title::Other
        };
    }
    if body.len() < MAX_TITLE_BYTES {
        Title::Incomplete
    } else {
        Title::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "aft-memory-ready";

    fn assert_every_split(bytes: &[u8], expected: &[u8]) {
        for split in 0..=bytes.len() {
            let mut gate = StartupFilter::new(TOKEN);
            let mut actual = gate.filter(&bytes[..split]).into_owned();
            actual.extend_from_slice(&gate.filter(&bytes[split..]));
            actual.extend(gate.finish());
            assert_eq!(actual, expected, "split at {split}");
        }
    }

    #[test]
    fn windows_pty_startup_removes_cmd_gate_prefix_without_changing_payload() {
        let payload = b"\x1b[31mhi\r\n\x1b]0;C:\\Windows\\cmd.exe\x07aft-memory-ready\r\n";
        let mut bytes = b"\x1b[6n\x1b[?9001h\x1b[?1004h\x1b[m\x1b]0;C:\\Windows\\system32\\cmd.exe\x07\x1b[?25haft-memory-ready\r\n\x1b]0;Administrator: C:\\Windows\\system32\\cmd.exe\x07".to_vec();
        bytes.extend_from_slice(payload);
        assert_every_split(&bytes, payload);
    }

    #[test]
    fn windows_pty_startup_removes_a_title_that_comes_after_the_echo() {
        let gate = b"\x1b[?9001haft-memory-ready\r\n";
        let title = b"\x1b[?25h\x1b]0;Administrator: C:\\Windows\\system32\\cmd.exe\x07";
        assert_every_split(&[&gate[..], title, b"hi\r\n"].concat(), b"hi\r\n");
        for payload in [
            &b"\x1b[?25hhi\r\n"[..],
            b"\x1b[?25h",
            b"\x1b[?25h\x1b]0;editor\x07",
        ] {
            assert_every_split(&[&gate[..], payload].concat(), payload);
        }
    }

    #[test]
    fn windows_pty_startup_preserves_diagnostics_and_unknown_escapes() {
        for payload in [
            b"cmd: starter did not launch the shell\r\n".as_slice(),
            b"aft-memory-readyX\r\n",
            b"\x1b]0;legitimate title\x07hi\r\n",
            b"\x1b]0;unfinished title",
        ] {
            assert_every_split(payload, payload);
        }
        assert_every_split(
            b"\x1b]2;C:\\Windows\\System32\\CMD.EXE\x1b\\hi\r\n",
            b"hi\r\n",
        );
    }
}
