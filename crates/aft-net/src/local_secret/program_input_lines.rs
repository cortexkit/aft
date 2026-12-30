use super::{NothingGiven, Program, Refusal};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    Shape,
    Unavailable(&'static str),
    Windows,
    VaultTooOld,
    NotListed,
    Changed,
    Refused(&'static str),
    NotFound,
    TooLong,
    Unshowable,
    NoPassword,
    Declined,
    Expired,
    TooManyOpen,
    NoAppCanShow,
    ComputerRemoved,
    Unverified,
    HiddenProcesses,
    TooShort(usize),
    Interrupted,
    Closed,
    Unusable,
    StartUsed,
    Stale,
    Other(Refusal<'static>),
}

impl Reason {
    pub fn render(self, program: &str, label: &str) -> (&'static str, String) {
        let line = |refusal: Refusal<'_>| (refusal.code(), refusal.render());
        let why = |reason| match reason {
            "script" => "it's a script",
            "shell" => "it's a shell",
            "interpreter" => "it runs scripts",
            "runs_programs" => "it starts other programs",
            "passes_input_on" => "it passes its input on",
            "raises_rights" => "it runs with raised rights",
            _ => "it isn't a program file on this computer",
        };
        let program = visible(program);
        match self {
            Self::Shape => ("program_input_shape", format!("AFT gives a saved password to a program only when this is the whole command: `<program> <arguments> <<< '{{{{ck-secret:{label}}}}}'`, with literal words and nothing before or after it. The command did not run.")),
            Self::Unavailable(reason) => ("program_input_unavailable", format!("A saved password for a program isn't available for {reason}; the command did not run.")),
            Self::Windows => ("program_input_unsupported_os", "AFT can't give a saved password to a program on Windows yet; the command did not run.".into()),
            Self::VaultTooOld => ("program_input_vault_too_old", "The Credential Vault on this computer is too old to give a saved password to a program. Ask the person to update CortexKit with `ck upgrade`. The command did not run.".into()),
            Self::NotListed => ("program_not_listed", format!("The saved password `{label}` isn't allowed for `{program}`, so the command did not run. Only the person can add the program, in Alfonso under \"Sign-ins & keys\" or with `ck auth`.")),
            Self::Changed => ("program_changed", format!("`{program}` has changed since the person allowed it for `{label}`, for example by an update, so the command did not run. Ask the person to confirm the new version, in Alfonso under \"Sign-ins & keys\" or with `ck auth`.")),
            Self::Refused(reason) => ("program_refused", format!("`{program}` can't get a saved password because {}, so the command did not run.", why(reason))),
            Self::NotFound => ("program_input_not_found", format!("`{program}` wasn't found, so the command did not run.")),
            Self::TooLong => line(Refusal::SecretCommandTooLong),
            Self::Unshowable => ("program_input_unshowable", "An argument has a line break or an invisible character, which the card can't show. The command did not run.".into()),
            Self::NoPassword => ("not_found", format!("The vault has no password with the name `{label}` for you, so the command did not run. Ask the person to check the name.")),
            Self::Declined => ("secret_not_approved", format!("The person declined to give `{label}` to `{program}`, so the program didn't start. They can be asked again a minute after their answer.")),
            Self::Expired => ("secret_approval_expired", format!("Nobody answered the card for `{label}` in time, so the program didn't start.")),
            Self::TooManyOpen => line(Refusal::nothing(Program::Door, NothingGiven::TooManyOpen)),
            Self::NoAppCanShow => ("program_input_no_app", format!("No connected app can show the question about `{label}`, so the program didn't start. Ask the person to open Alfonso on this computer or the phone, or to update it there.")),
            Self::ComputerRemoved => line(Refusal::SecretComputerRemoved),
            Self::Unverified => ("program_input_unverified", format!("AFT couldn't confirm that the program it started is the `{program}` that the person allowed. It ended the program and gave it no password.")),
            Self::HiddenProcesses => ("program_input_unverified", "This Linux hides running programs from each other (`hidepid`), so AFT can't check who gets the password. Nothing was sent.".to_owned()),
            Self::TooShort(n) => ("secret_not_maskable", format!("The saved password `{label}` is shorter than {n} characters. AFT can't hide so short a password in the output, so it doesn't use it. The program didn't start.")),
            Self::Interrupted => ("secret_wait_interrupted", Refusal::nothing(Program::Door, NothingGiven::WaitInterrupted).render()),
            Self::Closed => ("program_input_closed", format!("`{program}` ended without reading the password.")),
            Self::Unusable => ("program_value_unusable", format!("The saved password `{label}` isn't one line of text, so AFT can't give it to a program. The program didn't start.")),
            Self::StartUsed => ("start_used", "The answer to this start got lost, so the program didn't start. Run the command again; the person is asked once more.".into()),
            Self::Stale => ("program_stale", format!("`{program}` was being changed just now, so the program didn't start. Run the command again.")),
            Self::Other(refusal) => line(refusal),
        }
    }
}

pub fn visible(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars() {
        if ch == '`'
            || super::super::statement::program_input::invisible(ch.encode_utf8(&mut [0; 4]))
        {
            result.extend(ch.escape_unicode());
        } else {
            result.push(ch);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_input_refusal_lines_name_the_requested_program_and_label() {
        for (reason, sentence) in [
            (Reason::NotListed, "The saved password `backup` isn't allowed for `reader`, so the command did not run. Only the person can add the program, in Alfonso under \"Sign-ins & keys\" or with `ck auth`."),
            (Reason::Changed, "`reader` has changed since the person allowed it for `backup`, for example by an update, so the command did not run. Ask the person to confirm the new version, in Alfonso under \"Sign-ins & keys\" or with `ck auth`."),
            (Reason::Refused("script"), "`reader` can't get a saved password because it's a script, so the command did not run."),
            (Reason::NoPassword, "The vault has no password with the name `backup` for you, so the command did not run. Ask the person to check the name."),
            (Reason::Declined, "The person declined to give `backup` to `reader`, so the program didn't start. They can be asked again a minute after their answer."),
            (Reason::Expired, "Nobody answered the card for `backup` in time, so the program didn't start."),
            (Reason::NoAppCanShow, "No connected app can show the question about `backup`, so the program didn't start. Ask the person to open Alfonso on this computer or the phone, or to update it there."),
            (Reason::Unverified, "AFT couldn't confirm that the program it started is the `reader` that the person allowed. It ended the program and gave it no password."),
            (Reason::HiddenProcesses, "This Linux hides running programs from each other (`hidepid`), so AFT can't check who gets the password. Nothing was sent."),
            (Reason::Unusable, "The saved password `backup` isn't one line of text, so AFT can't give it to a program. The program didn't start."),
            (Reason::StartUsed, "The answer to this start got lost, so the program didn't start. Run the command again; the person is asked once more."),
            (Reason::Stale, "`reader` was being changed just now, so the program didn't start. Run the command again."),
        ] {
            assert_eq!(reason.render("reader", "backup").1, sentence, "{reason:?}");
        }
    }
}
