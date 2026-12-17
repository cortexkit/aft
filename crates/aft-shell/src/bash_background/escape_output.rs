const APPROVED: &str =
    "sandbox escape: ran outside the sandbox (programs allowed for this project)";
pub(super) const MAX_HEADER_BYTES: u64 = APPROVED.len() as u64 + 2;

pub(super) fn header_len(bytes: &[u8]) -> usize {
    let Some(rest) = bytes.strip_prefix(APPROVED.as_bytes()) else {
        return 0;
    };
    APPROVED.len()
        + if rest.starts_with(b"\r\n") {
            2
        } else if rest.starts_with(b"\n") {
            1
        } else {
            return 0;
        }
}

#[cfg(unix)]
pub(crate) fn launch_prefix(mut pins: String) -> String {
    use std::fmt::Write as _;
    // Both the pin lines and the notice are bound before the grant can be used.
    // A closed stdout must not change the command's status or stop it running.
    writeln!(pins, "builtin printf '%s\\n' '{APPROVED}' || builtin :").unwrap();
    pins
}
