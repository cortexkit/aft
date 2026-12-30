use std::ffi::OsString;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Ssh,
    Scp,
    Sftp,
}

pub(crate) struct Options<'a> {
    identities: Vec<Identity<'a>>,
    pub(crate) use_known_hosts: bool,
    pub(crate) jump: bool,
    pub(crate) own_ssh: bool,
}

struct Identity<'a> {
    value: &'a str,
    // The argument to replace and its option prefix, if joined. IdentityFile
    // values keep their original argument and only get a prepended copy.
    argument: Option<(usize, &'a str)>,
}

#[cfg_attr(windows, derive(serde::Deserialize))]
pub(crate) struct KeyCopy {
    pub(crate) name: String,
    pub(crate) original: String,
    pub(crate) copy: String,
    pub(crate) prepended: String,
}

/// Inspect SSH options, not the remote command that follows the destination.
pub(crate) fn options<'a>(kind: Kind, args: impl Iterator<Item = Option<&'a str>>) -> Options<'a> {
    let mut options = Options {
        identities: Vec::new(),
        use_known_hosts: true,
        jump: false,
        own_ssh: false,
    };
    let (flags_only, with_value) = match kind {
        Kind::Ssh => ("46AaCfGgKkMNnqsTtVvXxYy", "BbcDEeFIiJLlmOoPpQRSWw"),
        Kind::Scp => ("12346ABCTdfOpqRrstv", "DFJMPSciloX"),
        Kind::Sftp => ("1246AafhNpqrvC", "cDilosSbBFJPRX"),
    };
    let mut args = args.enumerate();
    let mut host_seen = false;
    'options: while let Some((at, Some(arg))) = args.next() {
        if arg == "--" {
            break;
        }
        let flags = match arg.strip_prefix('-').filter(|flags| !flags.is_empty()) {
            Some(flags) => flags,
            None if kind == Kind::Ssh && !host_seen => {
                host_seen = true;
                continue;
            }
            None => break,
        };
        for (offset, flag) in flags.char_indices() {
            if flags_only.contains(flag) {
                continue;
            }
            if !with_value.contains(flag) {
                break 'options;
            }
            let end = offset + flag.len_utf8();
            let inline = &flags[end..];
            let (value, argument) = if inline.is_empty() {
                let (at, value) = args.next().unwrap_or((at, None));
                (value, (at, ""))
            } else {
                (Some(inline), (at, &arg[..1 + end]))
            };
            match (flag, value) {
                ('F', _) => options.use_known_hosts = false,
                ('J', _) => options.jump = true,
                ('S', _) if kind != Kind::Ssh => options.own_ssh = true,
                ('i', Some(value)) => options.identities.push(Identity {
                    value,
                    argument: Some(argument),
                }),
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
                        options.identities.push(Identity {
                            value: value
                                .trim_start_matches(|c: char| c == '=' || c.is_whitespace())
                                .trim_matches('"'),
                            argument: None,
                        });
                    }
                }
                _ => {}
            }
            break;
        }
    }
    options
}

fn names_key(arg: &str, name: &str) -> bool {
    let Some((folder, file)) = arg.rsplit_once(['/', '\\']) else {
        return false;
    };
    let folder = folder.rsplit(['/', '\\']).next().unwrap_or(folder);
    folder == ".ssh" && file.strip_suffix(".pub").unwrap_or(file) == name
}

/// A suffix alone still gets the old prepended copy; it could refer to a key
/// outside the real home, so the launcher must not replace it.
pub(crate) fn key_arguments(
    options: &Options<'_>,
    keys: &[KeyCopy],
) -> (Vec<OsString>, Vec<(usize, OsString)>) {
    let mut added = Vec::new();
    let mut replaced = Vec::new();
    for key in keys {
        let mut prepend = false;
        let home = format!("~/.ssh/{}", key.name);
        for identity in &options.identities {
            if !names_key(identity.value, &key.name) {
                continue;
            }
            let path = identity
                .value
                .strip_suffix(".pub")
                .unwrap_or(identity.value);
            if let Some((at, prefix)) = identity.argument {
                if path == home || path.replace('\\', "/") == key.original {
                    replaced.push((at, format!("{prefix}{}", key.copy).into()));
                    continue;
                }
            }
            prepend = true;
        }
        if prepend {
            added.extend(["-i".into(), key.prepended.clone().into()]);
        }
    }
    (added, replaced)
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
    use std::ffi::OsStr;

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
                .flat_map(|identity| {
                    ["work", "remote"]
                        .into_iter()
                        .filter(move |name| names_key(identity.value, name))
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

    #[test]
    fn ssh_starter_round_trips_only_in_place_identity_replacements() {
        let keys = ["work", "other"].map(|name| KeyCopy {
            name: name.into(),
            original: format!("C:/home dir/.ssh/{name}"),
            copy: format!("C:/control dir/keys/{name}.pub"),
            prepended: format!("C:/control dir/keys/./{name}.pub"),
        });
        let [work, other] = &keys;
        let joined = format!("-vi{}", work.copy);
        let absolute = r"C:\home dir\.ssh\work";
        let remote = ["", "literal 'and\" quotes\nnext", "-i", absolute, ""];
        for (kind, input, expected) in [
            (
                Kind::Ssh,
                [
                    &[
                        "-i",
                        "~/.ssh/other",
                        "-vi~/.ssh/work.pub",
                        "-4vi",
                        absolute,
                        "host",
                    ][..],
                    &remote,
                ]
                .concat(),
                [
                    &["-i", &other.copy, &joined, "-4vi", &work.copy, "host"][..],
                    &remote,
                ]
                .concat(),
            ),
            (
                Kind::Ssh,
                vec![
                    "-i",
                    r"D:\other\.ssh\work",
                    "-oIdentityFile=~/.ssh/other",
                    "host",
                ],
                vec![
                    "-i",
                    &work.prepended,
                    "-i",
                    &other.prepended,
                    "-i",
                    r"D:\other\.ssh\work",
                    "-oIdentityFile=~/.ssh/other",
                    "host",
                ],
            ),
            (
                Kind::Ssh,
                vec!["-E", "-i", absolute, "host", "-i", absolute],
                vec!["-E", "-i", absolute, "host", "-i", absolute],
            ),
            (
                Kind::Ssh,
                vec!["host", "-i", absolute],
                vec!["host", "-i", &work.copy],
            ),
            (
                Kind::Ssh,
                vec!["host", "-v", "-i", absolute, "cmd", "-i", absolute],
                vec!["host", "-v", "-i", &work.copy, "cmd", "-i", absolute],
            ),
            (
                Kind::Ssh,
                vec!["-p", "22", "host", "-vi", absolute],
                vec!["-p", "22", "host", "-vi", &work.copy],
            ),
            (
                Kind::Ssh,
                vec!["--", "host", "-i", absolute],
                vec!["--", "host", "-i", absolute],
            ),
            (
                Kind::Ssh,
                vec!["host", "-i", absolute, "--", "-i", absolute],
                vec!["host", "-i", &work.copy, "--", "-i", absolute],
            ),
            (
                Kind::Ssh,
                vec![
                    "-vE-i~/.ssh/work",
                    "-i",
                    "~/.ssh/unknown",
                    "--",
                    "host",
                    "-i",
                    absolute,
                ],
                vec![
                    "-vE-i~/.ssh/work",
                    "-i",
                    "~/.ssh/unknown",
                    "--",
                    "host",
                    "-i",
                    absolute,
                ],
            ),
            (
                Kind::Scp,
                vec!["-Bi", absolute, "local", "h:dest", "-i", absolute],
                vec!["-Bi", &work.copy, "local", "h:dest", "-i", absolute],
            ),
            (
                Kind::Sftp,
                vec!["-B", "-i", absolute, "host"],
                vec!["-B", "-i", absolute, "host"],
            ),
            (
                Kind::Sftp,
                vec!["-pi", absolute, "host"],
                vec!["-pi", &work.copy, "host"],
            ),
        ] {
            let mut args = input.iter().map(OsString::from).collect::<Vec<_>>();
            let (added, replacements) =
                key_arguments(&options(kind, args.iter().map(|arg| arg.to_str())), &keys);
            for (at, replacement) in replacements {
                args[at] = replacement;
            }
            let forwarded = added.iter().chain(&args).map(OsString::as_os_str);
            let units = |arg: &OsStr| arg.to_str().unwrap().encode_utf16().collect::<Vec<_>>();
            assert_eq!(
                crt_arguments(&command_line(forwarded.map(units))),
                expected
                    .iter()
                    .map(|arg| units(OsStr::new(arg)))
                    .collect::<Vec<_>>(),
                "{input:?}"
            );
        }
    }
}
