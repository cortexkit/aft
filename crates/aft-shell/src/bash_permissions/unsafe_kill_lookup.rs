use super::{is_null_signal, judge_script, signal_option, ByNameSyntax, Platform, Scan, Word};

#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    Pgrep { args: Vec<String>, pattern: String },
    Killall { names: Vec<String> },
}

pub fn lookups(source: &str, platform: Platform) -> Vec<Lookup> {
    // Use the same cheap prefilter as the command-text check, including for
    // quoted or wrapped command names.
    if !source
        .as_bytes()
        .windows(4)
        .any(|bytes| bytes.eq_ignore_ascii_case(b"kill"))
    {
        return Vec::new();
    }
    let mut lookups = Vec::new();
    super::super::scan_limit::within(source, || {
        judge_script(source, platform, 0, &mut Scan::Lookup(&mut lookups));
    });
    lookups
}

pub(super) fn translate(
    program: &str,
    words: &[Word],
    syntax: &ByNameSyntax,
    platform: Platform,
) -> Option<Lookup> {
    let mut index = 1;
    // Both programs accept a signal as the first argument. Do not treat later
    // signal-looking words as options: getopt may see them as flags or names.
    if let Some(signal) = words.get(index).and_then(signal_option) {
        if !sending_signal(signal, platform) {
            return None;
        }
        index += 1;
    }
    if program == "killall" {
        return killall(words.get(index..)?);
    }

    let mut args = Vec::new();
    let mut patterns = Vec::new();
    let mut options_ended = false;
    while let Some(word) = words.get(index) {
        let literal = word.literal()?;
        if options_ended || !literal.starts_with('-') || literal == "-" {
            patterns.push(literal);
            options_ended = platform == Platform::MacOs || options_ended;
            index += 1;
            continue;
        }
        if literal == "--" {
            options_ended = true;
            index += 1;
            continue;
        }
        let (settings, next) = syntax.options.read(words, index)?;
        for (flag, value) in settings {
            match (platform, flag) {
                (Platform::Linux, "signal") => {
                    if !sending_signal(value, platform) {
                        return None;
                    }
                    continue;
                }
                (Platform::Linux, "q" | "queue") if value.parse::<i32>().is_err() => return None,
                // These change how pkill sends or reports the signal, not who
                // receives it. pgrep does not accept them.
                (
                    Platform::Linux,
                    "c" | "count" | "e" | "echo" | "m" | "mrelease" | "q" | "queue",
                )
                | (Platform::MacOs, "l") => {
                    continue;
                }
                // The lookup does not run in the command's process tree or
                // session. Interactive and listing forms are not probed.
                (_, "A" | "ignore-ancestors") | (Platform::MacOs, "D" | "I" | "q" | "d") => {
                    return None
                }
                // A zero denotes the caller's own group or session. Relative
                // pidfiles can resolve differently after an in-script `cd`.
                (_, "g" | "pgroup" | "s" | "session")
                    if value.split(',').any(|v| v.parse::<u32>() == Ok(0)) =>
                {
                    return None;
                }
                (_, "F" | "pidfile") if !std::path::Path::new(value).is_absolute() => {
                    return None;
                }
                // Recent procps versions use the chosen signal to select
                // processes with a handler, so dropping it would change the match.
                (Platform::Linux, "H" | "require-handler") => return None,
                _ => {}
            }
            if flag.len() == 1 {
                args.push(format!("-{flag}{value}"));
            } else if syntax.options.long_values.contains(&flag) {
                args.push(format!("--{flag}={value}"));
            } else {
                args.push(format!("--{flag}"));
            }
        }
        index = next;
    }
    // Linux's pgrep takes one pattern; macOS's accepts several.
    if platform == Platform::Linux && patterns.len() > 1 {
        return None;
    }
    if !patterns.is_empty() {
        args.push("--".into());
        args.extend(patterns.iter().map(|pattern| (*pattern).to_owned()));
    } else if args.is_empty() {
        return None;
    }
    Some(Lookup::Pgrep {
        args,
        pattern: patterns.join(" "),
    })
}

/// Only a plain list of names is portable enough to check. Pathnames, patterns,
/// case folding and selectors such as a username have distinct native rules.
fn killall(words: &[Word]) -> Option<Lookup> {
    let names = words
        .iter()
        .map(|word| {
            let name = word.literal()?;
            (!name.is_empty() && !name.starts_with('-') && !name.contains('/'))
                .then(|| name.to_owned())
        })
        .collect::<Option<Vec<_>>>()?;
    (!names.is_empty()).then_some(Lookup::Killall { names })
}

fn sending_signal(signal: &str, platform: Platform) -> bool {
    if let Ok(number) = signal.parse::<u32>() {
        let last = if platform == Platform::MacOs { 31 } else { 64 };
        return number > 0 && number <= last;
    }
    if is_null_signal(signal) {
        return false;
    }
    let word = Word {
        text: format!("-{signal}"),
        complete: true,
    };
    signal_option(&word).is_some()
}

#[cfg(test)]
mod tests {
    use super::{lookups, Lookup};
    use crate::bash_permissions::unsafe_kill::Platform::{Linux, MacOs};

    fn pgrep(args: &[&str], pattern: &str) -> Lookup {
        Lookup::Pgrep {
            args: args.iter().map(|arg| (*arg).into()).collect(),
            pattern: pattern.into(),
        }
    }

    #[test]
    fn unsafe_kill_lookup_in_lists_and_literal_scripts() {
        for platform in [MacOs, Linux] {
            assert_eq!(
                lookups(
                    "true; bash -c 'pkill -9 -fi marker && pkill -SIGTERM -P 42 other'",
                    platform
                ),
                [
                    pgrep(&["-f", "-i", "--", "marker"], "marker"),
                    pgrep(&["-P42", "--", "other"], "other")
                ]
            );
            for command in [
                "pgrep -f marker",
                "pkill -0 marker",
                "pkill -f \"$MARKER\"",
                "pkill mark*",
                "pkill -f $(echo marker)",
                "bash -c \"pkill $MARKER\"",
                "echo 'pkill -f marker'",
                "pkill -g0 marker",
                "pkill -F pidfile marker",
                "killall -l",
                "killall -0 worker",
                "killall -I worker",
                "killall /usr/bin/worker",
            ] {
                assert!(
                    lookups(command, platform).is_empty(),
                    "{platform:?}: {command}"
                );
            }
            assert_eq!(
                lookups("killall -KILL worker helper", platform),
                [Lookup::Killall {
                    names: vec!["worker".into(), "helper".into()]
                }]
            );
        }
    }

    #[test]
    fn unsafe_kill_lookup_linux_signal_and_procps_options() {
        assert_eq!(
            lookups("pkill marker --signal KILL -e -c --full", Linux),
            [pgrep(&["--full", "--", "marker"], "marker")]
        );
        // Windows doesn't read this as a full path, and has no `pkill`.
        #[cfg(not(windows))]
        assert_eq!(
            lookups("pkill --signal=SIGTERM -L -F /tmp/file marker", Linux),
            [pgrep(&["-L", "-F/tmp/file", "--", "marker"], "marker")]
        );
        for command in [
            "pkill --signal=0 marker",
            "pkill --signal=unknown marker",
            "pkill --queue=bogus marker",
            "pkill -H marker",
            "pkill -A marker",
            "pkill marker another",
            "pkill -l marker",
            "killall -e worker",
            "killall -r worker",
        ] {
            assert!(lookups(command, Linux).is_empty(), "{command}");
        }
    }

    #[test]
    fn unsafe_kill_lookup_macos_keeps_patterns_and_drops_display_flag() {
        assert_eq!(
            lookups("pkill -TERM -lf marker another", MacOs),
            [pgrep(&["-f", "--", "marker", "another"], "marker another")]
        );
        for command in [
            "pkill --signal SIGTERM marker",
            "pkill -I marker",
            "pkill -d : marker",
            "killall -s worker",
            "killall -m worker",
        ] {
            assert!(lookups(command, MacOs).is_empty(), "{command}");
        }
    }
}
