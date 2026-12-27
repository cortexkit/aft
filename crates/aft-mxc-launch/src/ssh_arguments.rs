#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Ssh,
    Scp,
    Sftp,
}

pub(crate) struct Options<'a> {
    pub(crate) identities: Vec<&'a str>,
    pub(crate) use_known_hosts: bool,
    pub(crate) jump: bool,
    pub(crate) own_ssh: bool,
}

/// Inspect SSH options only; the original arguments are always forwarded.
pub(crate) fn options<'a>(kind: Kind, args: impl Iterator<Item = Option<&'a str>>) -> Options<'a> {
    let mut options = Options {
        identities: Vec::new(),
        use_known_hosts: true,
        jump: false,
        own_ssh: false,
    };
    let with_value = match kind {
        Kind::Ssh => "BbcDEeFIiJLlmOoPpQRSWw",
        Kind::Scp => "cDFiJloPSX",
        Kind::Sftp => "BbcDFiJloPRSsX",
    };
    let mut args = args;
    let mut host_seen = false;
    while let Some(Some(arg)) = args.next() {
        let flags = match arg.strip_prefix('-') {
            Some(flags) if !flags.is_empty() && flags != "-" => flags,
            Some(_) => break,
            None if kind == Kind::Ssh && !host_seen => {
                host_seen = true;
                continue;
            }
            None => break,
        };
        for (offset, flag) in flags.char_indices() {
            if !with_value.contains(flag) {
                continue;
            }
            let inline = &flags[offset + flag.len_utf8()..];
            let value = if inline.is_empty() {
                args.next().flatten()
            } else {
                Some(inline)
            };
            match (flag, value) {
                ('F', _) => options.use_known_hosts = false,
                ('J', _) => options.jump = true,
                ('S', _) if kind != Kind::Ssh => options.own_ssh = true,
                ('i', Some(value)) => options.identities.push(value),
                ('o', Some(value)) => {
                    let value = value.trim_start();
                    let split = value
                        .find(|c: char| c == '=' || c.is_whitespace())
                        .unwrap_or(value.len());
                    let (name, value) = value.split_at(split);
                    if name.eq_ignore_ascii_case("UserKnownHostsFile") {
                        options.use_known_hosts = false;
                    } else if name.eq_ignore_ascii_case("ProxyJump") {
                        options.jump = true;
                    } else if name.eq_ignore_ascii_case("IdentityFile") {
                        options.identities.push(
                            value
                                .trim_start_matches(|c: char| c == '=' || c.is_whitespace())
                                .trim_matches('"'),
                        );
                    }
                }
                _ => {}
            }
            break;
        }
    }
    options
}

pub(crate) fn names_key(arg: &str, name: &str) -> bool {
    let Some((folder, file)) = arg.rsplit_once(['/', '\\']) else {
        return false;
    };
    let folder = folder.rsplit(['/', '\\']).next().unwrap_or(folder);
    folder == ".ssh" && file.strip_suffix(".pub").unwrap_or(file) == name
}

/// Quote UTF-16 for the Windows C runtime, without converting through Unicode
/// or passing through a shell. Only backslashes next to quotes need escaping.
pub(crate) fn command_line(
    args: impl IntoIterator<Item = impl IntoIterator<Item = u16>>,
) -> Vec<u16> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut line = Vec::new();
    for arg in args {
        if !line.is_empty() {
            line.push(b' ' as u16);
        }
        line.push(QUOTE);
        let mut slashes = 0;
        for unit in arg {
            if unit == SLASH {
                slashes += 1;
                continue;
            }
            line.extend(std::iter::repeat_n(
                SLASH,
                if unit == QUOTE {
                    slashes * 2 + 1
                } else {
                    slashes
                },
            ));
            line.push(unit);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n(SLASH, slashes * 2));
        line.push(QUOTE);
    }
    line.push(0);
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode the argument rules documented for the Windows C runtime. The
    /// executable name is separately quoted and may never itself contain `"`.
    fn crt_arguments(line: &[u16]) -> Vec<Vec<u16>> {
        let mut line = line.strip_suffix(&[0]).unwrap().iter().copied().peekable();
        let mut args = Vec::new();
        while line.peek().is_some() {
            let mut quoted = false;
            let mut arg = Vec::new();
            while let Some(unit) = line.next() {
                match unit {
                    32 | 9 if !quoted => break,
                    34 => quoted = !quoted,
                    92 => {
                        let mut count = 1;
                        while line.next_if_eq(&92).is_some() {
                            count += 1;
                        }
                        if line.next_if_eq(&34).is_some() {
                            arg.extend(std::iter::repeat_n(92, count / 2));
                            if count % 2 == 0 {
                                quoted = !quoted;
                            } else {
                                arg.push(34);
                            }
                        } else {
                            arg.extend(std::iter::repeat_n(92, count));
                        }
                    }
                    unit => arg.push(unit),
                }
            }
            args.push(arg);
        }
        args
    }

    #[test]
    fn ssh_starter_round_trips_windows_arguments() {
        for args in [
            vec![""],
            vec!["-i", r"C:\with spaces\id.pub", ""],
            vec![r#"\"quoted"#, r#"two\\"slashes"#, r"end\\", "next"],
            vec!["日本語 🦊", "a\tb", "%PATH%^!&|<>", "\"\""],
            vec![
                "-o",
                r#"UserKnownHostsFile="D:/Name with space/known_hosts""#,
            ],
        ] {
            let args = std::iter::once(r"C:\Program Files\OpenSSH\ssh.exe")
                .chain(args)
                .map(|arg| arg.encode_utf16().collect::<Vec<_>>())
                .collect::<Vec<_>>();
            assert_eq!(
                crt_arguments(&command_line(args.iter().map(|arg| arg.iter().copied()))),
                args
            );
        }
        let unpaired_surrogate = [0xD800];
        assert_eq!(
            crt_arguments(&command_line([unpaired_surrogate])),
            vec![unpaired_surrogate]
        );
    }

    #[test]
    fn ssh_starter_respects_explicit_ssh_options_and_only_copies_named_keys() {
        for (kind, args, expected) in [
            (
                Kind::Ssh,
                vec![
                    "-vi",
                    r"C:\space dir\.ssh\work",
                    "host",
                    "do",
                    "-i",
                    "~/.ssh/remote",
                ],
                (true, false, false, vec!["work"]),
            ),
            (
                Kind::Ssh,
                vec![
                    "-oUSERKNOWNHOSTSFILE=local",
                    "-o",
                    "IdentityFile=~/.ssh/work.pub",
                    "-Jjump",
                    "host",
                ],
                (false, true, false, vec!["work"]),
            ),
            (
                Kind::Scp,
                vec!["-B", "-i~/.ssh/work", "-Fconfig", "local", "host:dest"],
                (false, false, false, vec!["work"]),
            ),
            (
                Kind::Sftp,
                vec![
                    "-S",
                    "own.exe",
                    "-p",
                    "-iother/work",
                    "-i~/.ssh/work",
                    "host",
                ],
                (true, false, true, vec!["work"]),
            ),
        ] {
            let opts = options(kind, args.iter().copied().map(Some));
            let matched = opts
                .identities
                .iter()
                .flat_map(|arg| {
                    ["work", "remote"]
                        .into_iter()
                        .filter(move |name| names_key(arg, name))
                })
                .collect::<Vec<_>>();
            assert_eq!(
                (opts.use_known_hosts, opts.jump, opts.own_ssh, matched),
                expected,
                "{args:?}"
            );
        }
        assert!(!names_key("elsewhere/not.ssh/work", "work"));
    }
}
