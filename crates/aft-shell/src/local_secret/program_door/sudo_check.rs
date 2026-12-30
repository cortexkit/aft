//! Non-interactive policy checks. A listing must never run the requested command.

use super::Environment;
use crate::process_spawn::CommandExt as _;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Password {
    NotNeeded,
    Needed,
    PlainListingWorked,
}

enum Listing<'a> {
    Exact {
        options: Vec<&'a OsStr>,
        command: &'a [OsString],
        account: &'a str,
    },
    Plain {
        account: &'a str,
    },
    Unknown,
}

fn listing_shape(arguments: &[OsString]) -> Listing<'_> {
    let mut operands = arguments;
    let mut options = Vec::new();
    let mut plain = false;
    let mut account = "root";
    while let Some((word, rest)) = operands.split_first() {
        let Some(word) = word.to_str() else {
            return Listing::Unknown;
        };
        match word {
            "--" => {
                operands = rest;
                break;
            }
            "-u" | "--user" | "-g" | "--group" => {
                let Some((value, after)) = rest.split_first() else {
                    return Listing::Unknown;
                };
                let Some(value) = value.to_str() else {
                    return Listing::Unknown;
                };
                if value.is_empty() || value.starts_with('-') || value.chars().any(char::is_control)
                {
                    return Listing::Unknown;
                }
                if matches!(word, "-u" | "--user") {
                    account = value;
                } else {
                    // A plain listing can't prove the requested run-as group.
                    account = "";
                }
                options.extend([operands[0].as_os_str(), OsStr::new(value)]);
                operands = after;
                continue;
            }
            "-i" | "--login" | "-s" | "--shell" | "-v" | "--validate" | "-e" | "--edit" => {
                plain = true
            }
            "-k" | "--reset-timestamp" | "-n" | "--non-interactive" | "-S" | "--stdin" | "-A"
            | "--askpass" | "-b" | "--background" | "-E" | "--preserve-env" => {}
            _ if word.starts_with("--user=")
                || (word.starts_with("-u") && !word.starts_with("--")) =>
            {
                let value = word.strip_prefix("--user=").unwrap_or(&word[2..]);
                if value.is_empty() || value.starts_with('-') {
                    return Listing::Unknown;
                }
                account = value;
                options.push(operands[0].as_os_str());
            }
            _ if word.starts_with('-') => return Listing::Unknown,
            _ => break,
        }
        operands = rest;
    }
    if plain {
        Listing::Plain { account }
    } else if operands.is_empty()
        || operands.iter().any(|arg| {
            arg.to_str()
                .is_none_or(|arg| arg.chars().any(char::is_control))
        })
    {
        Listing::Unknown
    } else {
        Listing::Exact {
            options,
            command: operands,
            account,
        }
    }
}

pub(super) fn probe(
    executable: &Path,
    arguments: &[OsString],
    directory: &Path,
    environment: Option<&Environment>,
) -> Password {
    probe_with(arguments, |options, command| {
        let mut sudo = Command::new(executable);
        if let Some(environment) = environment {
            sudo.env_clear().envs(environment);
        }
        sudo.current_dir(directory).env("LC_ALL", "C").args(options);
        if !command.is_empty() {
            sudo.arg("--").args(command);
        }
        sudo.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output_locked()
            .ok()
    })
}

fn probe_with(
    arguments: &[OsString],
    mut run: impl FnMut(&[&OsStr], &[OsString]) -> Option<Output>,
) -> Password {
    fn opts(list: &str) -> [&OsStr; 3] {
        ["-k", "-n", list].map(OsStr::new)
    }
    let account = match listing_shape(arguments) {
        Listing::Unknown => return Password::Needed,
        Listing::Plain { account } => account,
        Listing::Exact {
            options,
            command,
            account,
        } => {
            let mut query = opts("-ll").to_vec();
            query.extend(options.iter().copied());
            let Some(result) = run(&query, command) else {
                return Password::Needed;
            };
            match exact_rule(&result) {
                ExactRule::NoPassword => return Password::NotNeeded,
                ExactRule::Unknown => return Password::Needed,
                ExactRule::NoRule => account,
            }
        }
    };
    let Some(result) = run(&opts("-l"), &[]) else {
        return Password::Needed;
    };
    if !result.status.success() {
        Password::Needed
    } else if plain_rule(&result, account) {
        Password::NotNeeded
    } else {
        Password::PlainListingWorked
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ExactRule {
    NoRule,
    NoPassword,
    Unknown,
}

fn exact_rule(output: &Output) -> ExactRule {
    let Ok(text) = std::str::from_utf8(&output.stdout) else {
        return ExactRule::Unknown;
    };
    if !output.stderr.is_empty() {
        return ExactRule::Unknown;
    }
    let text = text.trim_end_matches('\n');
    if text.is_empty() {
        return ExactRule::NoRule;
    }
    if !output.status.success() {
        return ExactRule::Unknown;
    }
    // Older sudo and sudo-rs print just the command even with -ll. Never
    // treat that (or a successful exit) as a rule.
    if text.starts_with('/') && !text.contains('\n') {
        return ExactRule::NoRule;
    }
    let mut lines = text.lines();
    if !lines
        .next()
        .is_some_and(|line| line.starts_with("Sudoers entry: "))
    {
        return ExactRule::Unknown;
    }
    let mut run_as = false;
    let mut exempt = false;
    let mut commands = false;
    let mut saw_options = false;
    while let Some(line) = lines.next() {
        if let Some(value) = line
            .strip_prefix("    RunAsUsers: ")
            .filter(|_| !run_as && !commands)
        {
            run_as = !value.is_empty();
        } else if line.starts_with("    RunAsGroups: ") && run_as && !commands {
        } else if let Some(value) = line
            .strip_prefix("    Options: ")
            .filter(|_| !saw_options && !commands)
        {
            saw_options = true;
            let mut auth = value
                .split(',')
                .map(str::trim)
                .filter(|word| matches!(*word, "authenticate" | "!authenticate"));
            exempt = auth.next() == Some("!authenticate") && auth.next().is_none();
        } else if line == "    Commands:" && !commands {
            commands = true;
        } else if commands && line.starts_with('\t') {
        } else if line.starts_with("    Matched: /") && lines.next().is_none() {
            return if run_as && exempt && commands {
                ExactRule::NoPassword
            } else {
                ExactRule::Unknown
            };
        } else {
            return ExactRule::Unknown;
        }
    }
    ExactRule::Unknown
}

fn plain_rule(output: &Output, account: &str) -> bool {
    if !output.stderr.is_empty() || account.is_empty() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&output.stdout) else {
        return false;
    };
    let Some((header, last)) = text.trim_end().rsplit_once('\n') else {
        return false;
    };
    if !header.lines().any(|line| {
        line.starts_with("User ") && line.contains(" may run the following commands on")
    }) {
        return false;
    }
    let Some((run_as, command)) = last
        .trim_start()
        .strip_prefix('(')
        .and_then(|line| line.split_once(')'))
    else {
        return false;
    };
    command.trim_start() == "NOPASSWD: ALL"
        && (run_as == "ALL" || run_as == account || matches!((run_as, account), ("root", "#0")))
}

pub(super) fn fingerprint_available() -> bool {
    cfg!(target_os = "macos")
        && ["/etc/pam.d/sudo_local", "/etc/pam.d/sudo"]
            .iter()
            .any(|path| std::fs::read_to_string(path).is_ok_and(|text| pam_tid_active(&text)))
}

fn pam_tid_active(text: &str) -> bool {
    text.lines().any(|line| {
        let mut fields = line
            .split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace();
        fields.next() == Some("auth")
            && matches!(
                fields.next(),
                Some("required" | "requisite" | "sufficient" | "optional" | "binding")
            )
            && fields.next().is_some_and(|module| {
                Path::new(module).file_name() == Some(OsStr::new("pam_tid.so"))
            })
    })
}

#[cfg(test)]
#[path = "sudo_check_tests.rs"]
mod tests;
