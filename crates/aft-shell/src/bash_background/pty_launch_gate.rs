//! The start gate in front of a gated Unix PTY command.
//!
//! A gated PTY launch first runs a small `/bin/sh` gate that waits on the
//! terminal for one line before it execs the command. AFT holds that line back
//! until memory accounting, task scope placement, secret proxy setup or speech
//! sealing are in place. The gate must fail closed: dropping portable-pty's
//! terminal writer sends a newline and the VEOF character, so an aborted launch
//! delivers a bare line to the gate without meaning to start anything. The gate
//! therefore starts the command only when the line equals a random token made
//! for this launch, and exits non-zero on any other line, EOF, or a missing
//! token.
//!
//! The terminal echoes the token AFT writes, so the PTY reader removes that echo
//! from the start of the captured output with [`ReleaseEchoFilter`].

use std::borrow::Cow;

/// Environment variable that carries the launch token to the gate. The gate
/// unsets it before it execs the command, so user code never inherits it.
pub(crate) const TOKEN_ENV: &str = "AFT_PTY_LAUNCH_GATE";

/// The gate. `"$@"` is the command to exec after a matching release line.
/// The token is read into a shell variable that is never exported.
macro_rules! gate_script {
    () => {
        concat!(
            "__aft_gate=${AFT_PTY_LAUNCH_GATE-}; unset AFT_PTY_LAUNCH_GATE; ",
            "IFS= read -r __aft_line || exit 125; ",
            "[ -n \"$__aft_gate\" ] && [ \"$__aft_line\" = \"$__aft_gate\" ] || exit 125; ",
            "unset __aft_gate __aft_line; exec \"$@\""
        )
    };
}

/// The gate for a launch without a secret proxy.
pub(crate) const GATE: &str = gate_script!();

/// The gate for a secret-proxied launch: `$1` is the readiness file the
/// secret proxy waits for before it arms, written before the gate blocks.
pub(crate) const SECRET_READY_GATE: &str = concat!(
    "printf '%s' ready > \"$1\" || exit 125; shift; ",
    gate_script!()
);

/// A fresh random token for one launch: 32 lowercase hex characters, so it
/// contains no whitespace or shell-special characters.
pub(crate) fn new_token() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| format!("PTY launch gate token: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The bytes AFT writes to the terminal to release the gate.
pub(crate) fn release_line(token: &str) -> Vec<u8> {
    let mut line = Vec::with_capacity(token.len() + 1);
    line.extend_from_slice(token.as_bytes());
    line.push(b'\n');
    line
}

/// Removes the terminal's echo of the release line from the start of a gated
/// PTY's output.
///
/// The terminal can echo the token in the middle of a wrapper warning written
/// in pieces. The filter drops the first exact match for the random token
/// followed by `\r\n` or `\n`, even mid-line. It holds only a suffix that could
/// still be the echo (at most the token length plus two bytes) and passes
/// everything else through in order.
///
/// The Linux sandbox warning can include long lists of configured paths. The
/// 64 KiB window gives those lists room while bounding the work when the echo
/// never comes, without depending on how warning lines break.
pub(crate) struct ReleaseEchoFilter {
    echoes: Option<[Vec<u8>; 2]>,
    held: Vec<u8>,
    bytes_left: usize,
}

/// Size of the output window in which the complete echo must appear.
pub(crate) const MAX_BYTES_BEFORE_ECHO: usize = 64 * 1024;

impl ReleaseEchoFilter {
    pub(crate) fn new(token: &str) -> Self {
        let mut crlf_echo = Vec::with_capacity(token.len() + 2);
        crlf_echo.extend_from_slice(token.as_bytes());
        crlf_echo.extend_from_slice(b"\r\n");
        Self {
            echoes: Some([release_line(token), crlf_echo]),
            held: Vec::with_capacity(token.len() + 2),
            bytes_left: MAX_BYTES_BEFORE_ECHO,
        }
    }

    /// Feeds one read of PTY output and returns the bytes to capture. While a
    /// possible echo is undecided this can be empty.
    pub(crate) fn filter<'a>(&mut self, chunk: &'a [u8]) -> Cow<'a, [u8]> {
        let Some(echoes) = &self.echoes else {
            return Cow::Borrowed(chunk);
        };
        let mut output = Vec::new();
        for (index, &byte) in chunk.iter().enumerate() {
            self.bytes_left -= 1;
            self.held.push(byte);
            // A failed candidate can overlap the start of the real echo.
            // Keep the longest suffix that still matches either echo prefix.
            let (pass, matched) = (0..self.held.len())
                .find_map(|start| {
                    let suffix = &self.held[start..];
                    echoes
                        .iter()
                        .find(|echo| echo.starts_with(suffix))
                        .map(|echo| (start, echo.len() == suffix.len()))
                })
                .unwrap_or((self.held.len(), false));
            output.extend_from_slice(&self.held[..pass]);
            if matched || self.bytes_left == 0 {
                if !matched {
                    output.extend_from_slice(&self.held[pass..]);
                }
                self.echoes = None;
                self.held.clear();
                output.extend_from_slice(&chunk[index + 1..]);
                return Cow::Owned(output);
            }
            drop(self.held.drain(..pass));
        }
        Cow::Owned(output)
    }

    /// Output ended: returns whatever is still held back.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        self.echoes = None;
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn run(chunks: &[&[u8]]) -> Vec<u8> {
        let mut filter = ReleaseEchoFilter::new(TOKEN);
        let mut output = Vec::new();
        for chunk in chunks {
            output.extend_from_slice(&filter.filter(chunk));
        }
        output.extend_from_slice(&filter.finish());
        output
    }

    #[test]
    fn release_echo_is_dropped_when_split_across_reads() {
        let echo = format!("{TOKEN}\r\nhello\r\n");
        let bytes = echo.as_bytes();
        // Every split point, including inside the token and between \r and \n.
        for split in 0..=bytes.len() {
            let (head, tail) = bytes.split_at(split);
            assert_eq!(run(&[head, tail]), b"hello\r\n", "split at {split}");
        }
        let single: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(run(&single), b"hello\r\n");
        assert_eq!(run(&[format!("{TOKEN}\nrest").as_bytes()]), b"rest");
    }

    #[test]
    fn lines_that_are_not_the_token_pass_through_unchanged() {
        for output in [
            "\r\nafter blank line".to_string(),
            "plain output\r\n".to_string(),
            format!("{}x\r\n", &TOKEN[..TOKEN.len() - 1]),
            format!("{TOKEN}x\r\n"),
            format!("{TOKEN}\rx"),
            format!("{TOKEN} \r\n"),
            format!("note {}x and {}", &TOKEN[..15], &TOKEN[..10]),
            TOKEN[..10].to_string(),
        ] {
            let bytes = output.as_bytes();
            for split in 0..=bytes.len() {
                let (head, tail) = bytes.split_at(split);
                assert_eq!(run(&[head, tail]), bytes, "{output:?} split at {split}");
            }
        }
    }

    #[test]
    fn launcher_lines_before_the_echo_pass_and_the_echo_is_dropped() {
        let warning = "sandbox-launch: unenforced=[socket_deny] nested_write_deny_paths=[]\r\n";
        let warnings = warning.repeat(9);
        let output = format!("{warnings}{TOKEN}\r\nout");
        let bytes = output.as_bytes();
        let expected = format!("{warnings}out");
        for split in 0..=bytes.len() {
            let (head, tail) = bytes.split_at(split);
            assert_eq!(run(&[head, tail]), expected.as_bytes(), "split at {split}");
        }
        let single: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(run(&single), expected.as_bytes());
    }

    #[test]
    fn release_echo_in_the_middle_of_a_launcher_warning_is_dropped() {
        let expected =
            b"sandbox-launch: unenforced=[socket_deny] nested_write_deny_paths=[]\r\nout";
        for newline in ["\r\n", "\n"] {
            let output = format!(
                "sandbox-launch: unenforced=[socket_deny]{TOKEN}{newline} nested_write_deny_paths=[]\r\nout"
            );
            let bytes = output.as_bytes();
            for split in 0..=bytes.len() {
                let (head, tail) = bytes.split_at(split);
                assert_eq!(run(&[head, tail]), expected, "split at {split}");
            }
            let single: Vec<&[u8]> = bytes.chunks(1).collect();
            assert_eq!(run(&single), expected);
        }
    }

    #[test]
    fn release_echo_after_a_long_launcher_warning_is_dropped() {
        let paths = (0..256)
            .map(|index| format!("/workspace/blocked/project-{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let warning = format!(
            "sandbox-launch: unenforced=[socket_deny] nested_write_deny_paths=[{paths}]\r\n"
        );
        assert!(warning.len() > 4 * 1024);
        let output = format!("{warning}{TOKEN}\r\nout");
        let chunks: Vec<&[u8]> = output.as_bytes().chunks(1024).collect();
        assert_eq!(
            run(&chunks).strip_prefix(warning.as_bytes()),
            Some(b"out".as_slice())
        );
    }

    #[test]
    fn token_after_the_echo_or_past_the_bound_passes_through() {
        let echoed_then_again = format!("{TOKEN}\r\n{TOKEN}\r\n");
        assert_eq!(
            run(&[echoed_then_again.as_bytes()]),
            format!("{TOKEN}\r\n").as_bytes()
        );

        let before = "x".repeat(MAX_BYTES_BEFORE_ECHO - TOKEN.len() - 2);
        let within = format!("{before}{TOKEN}\r\nrest");
        let chunks: Vec<&[u8]> = within.as_bytes().chunks(100).collect();
        assert_eq!(run(&chunks), format!("{before}rest").as_bytes());

        let crossing = format!("x{within}");
        let (head, tail) = crossing.as_bytes().split_at(MAX_BYTES_BEFORE_ECHO);
        let mut filter = ReleaseEchoFilter::new(TOKEN);
        assert_eq!(&*filter.filter(head), head);
        assert_eq!(&*filter.filter(tail), tail);

        let long = format!("{}\r\n{TOKEN}\r\n", "x".repeat(MAX_BYTES_BEFORE_ECHO));
        let chunks: Vec<&[u8]> = long.as_bytes().chunks(100).collect();
        assert_eq!(run(&chunks), long.as_bytes());
    }

    #[test]
    fn overlapping_prefix_passes_through_without_hiding_the_echo() {
        let mut filter = ReleaseEchoFilter::new(TOKEN);
        let prefix = &TOKEN[..16];
        let output = format!("note {prefix}{TOKEN}\r");
        assert_eq!(
            &*filter.filter(output.as_bytes()),
            format!("note {prefix}").as_bytes()
        );
        assert_eq!(&*filter.filter(b"\nrest"), b"rest");
    }

    #[test]
    fn filter_never_holds_more_than_token_plus_two_bytes() {
        let mut filter = ReleaseEchoFilter::new(TOKEN);
        let prefix = format!("{TOKEN}\r");
        assert!(filter.filter(prefix.as_bytes()).is_empty());
        assert_eq!(filter.held.len(), TOKEN.len() + 1);
        let released = filter.filter(b"x");
        assert_eq!(&*released, format!("{TOKEN}\rx").as_bytes());
        assert!(filter.held.is_empty());
    }

    #[test]
    fn tokens_are_fresh_hex() {
        let first = new_token().unwrap();
        let second = new_token().unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    /// Runs the gate over a pipe with `input` as its stdin and returns its exit
    /// code and whether the gated command ran.
    fn gate(token: Option<&str>, input: &[u8]) -> (Option<i32>, bool) {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", GATE, "aft-memory-gate", "/bin/sh", "-c"])
            .arg(format!(
                "printf '%s' \"${{{TOKEN_ENV}-unset}}\" > '{}'",
                marker.display()
            ))
            .env_remove(TOKEN_ENV)
            .stdin(std::process::Stdio::piped());
        if let Some(token) = token {
            command.env(TOKEN_ENV, token);
        }
        let mut child = command.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input).unwrap();
        drop(stdin);
        let status = child.wait().unwrap();
        let ran = marker.exists();
        if ran {
            assert_eq!(
                std::fs::read_to_string(&marker).unwrap(),
                "unset",
                "the gated command inherited the token"
            );
        }
        (status.code(), ran)
    }

    #[test]
    fn gate_starts_the_command_only_on_its_exact_token() {
        assert_eq!(gate(Some(TOKEN), &release_line(TOKEN)), (Some(0), true));
        for input in [
            b"\n".to_vec(),
            b"\n\x04".to_vec(),
            Vec::new(),
            b"ready\n".to_vec(),
            format!("{TOKEN}x\n").into_bytes(),
            format!(" {TOKEN}\n").into_bytes(),
        ] {
            assert_eq!(
                gate(Some(TOKEN), &input),
                (Some(125), false),
                "input {input:?}"
            );
        }
        // Without a token in its environment the gate refuses even an empty
        // line, which would otherwise equal the missing token.
        assert_eq!(gate(None, b"\n"), (Some(125), false));
        assert_eq!(gate(Some(""), b"\n"), (Some(125), false));
    }
}
