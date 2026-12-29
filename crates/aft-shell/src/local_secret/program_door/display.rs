use super::{Request, Stop};
use crate::sandbox_spawn::sandbox_escape::has_forbidden_command_character;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

pub(super) const MAX_SHOWN_CHARACTERS: usize = 2_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShowError {
    Unreadable,
    TooLong,
}

impl ShowError {
    pub fn reason(self, request: &Request) -> Stop {
        match self {
            Self::TooLong => Stop::TooLong,
            Self::Unreadable => Stop::Line {
                line: format!("`{}` didn't start: its arguments hold characters that can't be shown to the person.", request.program()),
            },
        }
    }
}

pub fn too_long_line(request: &Request) -> String {
    format!("`{}` didn't start: the call is too long to show to the person. Use a shorter one, for example with a file.", request.program())
}

/// Quote for display without changing the transported arguments. The decision
/// supplies only the environment names that will be on the card.
pub fn shown_call<'a>(
    request: &Request,
    environment: impl IntoIterator<Item = (&'a str, &'a OsStr)>,
) -> Result<String, ShowError> {
    check_readable(request.working_directory().as_os_str())?;
    // Validate every argument before deciding which length limit applies.
    for arg in request.arguments() {
        check_readable(arg)?;
    }

    let mut shown = String::new();
    for (name, value) in environment {
        let value = check_readable(value)?;
        shown.push_str(name);
        shown.push('=');
        if !value.is_empty() {
            let quoted = quote(value);
            let assignment = format!("{name}={quoted}");
            if matches!(
                aft_base::log_redact::aft_redactor(value),
                std::borrow::Cow::Owned(_)
            ) || matches!(
                aft_base::log_redact::aft_redactor(&assignment),
                std::borrow::Cow::Owned(_)
            ) {
                shown.push_str("(hidden)");
            } else {
                shown.push_str(&quoted);
            }
        }
        shown.push(' ');
    }
    shown.push_str(&quote(request.program()));
    for arg in request.arguments() {
        shown.push(' ');
        shown.push_str(&quote(check_readable(arg)?));
    }
    if shown.chars().count() > MAX_SHOWN_CHARACTERS {
        return Err(ShowError::TooLong);
    }
    Ok(shown)
}

fn check_readable(value: &OsStr) -> Result<&str, ShowError> {
    let text = std::str::from_utf8(value.as_bytes()).map_err(|_| ShowError::Unreadable)?;
    if has_forbidden_command_character(text) {
        return Err(ShowError::Unreadable);
    }
    Ok(text)
}

pub(super) fn quote(text: &str) -> String {
    if text.contains(['\n', '\t', '\u{2028}', '\u{2029}']) {
        let mut quoted = String::from("$'");
        for ch in text.chars() {
            match ch {
                '\n' => quoted.push_str("\\n"),
                '\t' => quoted.push_str("\\t"),
                '\u{2028}' => quoted.push_str("\\u2028"),
                '\u{2029}' => quoted.push_str("\\u2029"),
                '\\' | '\'' => {
                    quoted.push('\\');
                    quoted.push(ch);
                }
                _ => quoted.push(ch),
            }
        }
        quoted.push('\'');
        quoted
    } else if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}
