//! The reply to a command that didn't run because its sandbox couldn't start.

/// How the launcher's refusal line starts.
const REFUSED: &str = "sandbox_unavailable:";
const MARKER: &[u8] = b"sandbox_unavailable";
/// The most characters of the launcher's reason that the reply repeats.
#[cfg(not(windows))]
const MAX_REASON_CHARS: usize = 300;

#[derive(Debug, PartialEq, Eq)]
pub enum StartFailureMarker {
    Unavailable,
    WindowsShellStart(u32),
}

pub fn read_start_failure_marker(source: impl std::io::Read) -> Option<StartFailureMarker> {
    use std::io::Read;
    let mut bytes = Vec::new();
    source
        .take(MARKER.len() as u64 + 6)
        .read_to_end(&mut bytes)
        .ok()?;
    match bytes.strip_prefix(MARKER)? {
        [] => Some(StartFailureMarker::Unavailable),
        // The MXC launcher publishes only the fixed record it validated,
        // never the child process's text. Still reject malformed markers.
        &[1, a, b, c, d] if cfg!(windows) || cfg!(test) => {
            Some(StartFailureMarker::WindowsShellStart(u32::from_le_bytes([
                a, b, c, d,
            ])))
        }
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn start_failure_marker_accepts_only_the_bounded_windows_record() {
    assert_eq!(
        read_start_failure_marker(MARKER),
        Some(StartFailureMarker::Unavailable)
    );
    assert_eq!(
        read_start_failure_marker(&b"sandbox_unavailable\x01\x05\0\0\0"[..]),
        Some(StartFailureMarker::WindowsShellStart(5)),
    );
    for bad in [
        &b"sandbox_unavailable\x01\x05\0\0\0\0"[..],
        &b"sandbox_unavailable\x02\x05\0\0\0"[..],
        &b"sandbox_unavailable\x01\x05\0\0"[..],
        &b"sandbox_unavailable: Access denied"[..],
    ] {
        assert_eq!(read_start_failure_marker(bad), None);
    }
}

/// The line in which the sandbox launcher says why it didn't start a command.
pub fn refusal_line(output: &str) -> Option<&str> {
    output
        .lines()
        .map(str::trim_end)
        .find(|line| line.starts_with(REFUSED))
}

/// The reply, with the reason from `output`: the command's captured output or
/// AFT's own error. `service` says whether the CortexKit service runs AFT.
/// Without it there is no `ck` command, and AFT's own doctor for that case
/// doesn't check the sandbox.
pub fn message(output: &str, service: bool) -> String {
    #[cfg(windows)]
    {
        let _ = (output, service);
        super::windows_mxc::START_FAILED.to_owned()
    }
    #[cfg(not(windows))]
    {
        let next = if service {
            "Ask the person to run `ck doctor`."
        } else {
            "Ask the person to repair it."
        };
        let reason = refusal_line(output).map_or("", |line| &line[REFUSED.len()..]);
        let reason = one_line(reason);
        if reason.is_empty() {
            format!("The command didn't run, because its sandbox couldn't start. {next}")
        } else {
            format!("The command didn't run, because its sandbox couldn't start: {reason}. {next}")
        }
    }
}

#[cfg(not(windows))]
fn one_line(text: &str) -> String {
    let text = text.replace(char::is_control, " ");
    let text = text.trim().trim_end_matches('.');
    match text.char_indices().nth(MAX_REASON_CHARS) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn the_reply_gives_the_reason_and_the_next_step() {
        let refused = "sandbox-launch: a\nsandbox_unavailable: bubblewrap namespace probe failed: bwrap: Unknown option --disable-userns (exit status: 1)\r\nmore\n";
        assert_eq!(
            message(refused, true),
            "The command didn't run, because its sandbox couldn't start: bubblewrap namespace probe failed: bwrap: Unknown option --disable-userns (exit status: 1). Ask the person to run `ck doctor`."
        );
        assert_eq!(
            message(refused, false),
            "The command didn't run, because its sandbox couldn't start: bubblewrap namespace probe failed: bwrap: Unknown option --disable-userns (exit status: 1). Ask the person to repair it."
        );
        assert_eq!(
            message("no reason here", true),
            "The command didn't run, because its sandbox couldn't start. Ask the person to run `ck doctor`."
        );
    }

    #[test]
    fn the_reason_is_one_bounded_line_without_control_characters() {
        let text = message(
            &format!(
                "sandbox_unavailable: bad\u{1b}[31m\tpath {}.",
                "é".repeat(1_000)
            ),
            true,
        );
        assert!(!text.contains(char::is_control), "{text}");
        assert!(text.contains("bad [31m path é"), "{text}");
        assert!(
            text.ends_with("é…. Ask the person to run `ck doctor`."),
            "{text}"
        );
        assert!(text.chars().count() < MAX_REASON_CHARS + 120, "{text}");
    }
}
