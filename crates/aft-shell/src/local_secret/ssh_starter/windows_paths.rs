/// Git for Windows's bundled OpenSSH uses drive mounts such as `/c`. The native build uses DOS paths,
/// where forward slashes avoid OpenSSH's config-file backslash escapes.
pub(super) enum Ssh {
    Native,
    Msys,
}

impl Ssh {
    pub(super) fn for_program(program: &str) -> Self {
        let program = program.replace('\\', "/").to_ascii_lowercase();
        if program.ends_with("/usr/bin/ssh.exe") {
            Self::Msys
        } else {
            Self::Native
        }
    }

    pub(super) fn spell(&self, path: &str) -> Option<String> {
        let dos = aft_base::windows_path::non_verbatim_path_text(path);
        let path = dos.as_deref().unwrap_or(path).replace('\\', "/");
        if path.starts_with("//") && !path.starts_with("//?") && !path.starts_with("//.") {
            return Some(path);
        }
        let (drive, rest) = path.split_once(":/")?;
        let [letter] = drive.as_bytes() else {
            return None;
        };
        if !letter.is_ascii_alphabetic() {
            return None;
        }
        match self {
            Self::Native => Some(path),
            Self::Msys => Some(format!("/{}/{rest}", letter.to_ascii_lowercase() as char)),
        }
    }
}

#[cfg(test)]
#[test]
fn ssh_starter_uses_the_clients_absolute_path_syntax() {
    use super::option_text;
    let native = Ssh::for_program(r"C:\Windows\System32\OpenSSH\ssh.exe");
    let msys = Ssh::for_program(r"C:\Program Files\Git\USR\bin\ssh.exe");
    let copied = r"\\?\D:\Names & 100%\日本語\known_hosts";
    for (client, path) in [
        (native, "D:/Names & 100%/日本語/known_hosts"),
        (msys, "/d/Names & 100%/日本語/known_hosts"),
    ] {
        let spelled = client.spell(copied).unwrap();
        assert_eq!(spelled, path);
        assert_eq!(
            client.spell(r"\\?\UNC\server\share\known_hosts").unwrap(),
            "//server/share/known_hosts"
        );
        assert!(client.spell(r"\\?\Volume{xyz}\name").is_none());
        assert!(client.spell("not-absolute").is_none());
        assert_eq!(
            option_text("UserKnownHostsFile", &spelled).unwrap(),
            format!("UserKnownHostsFile=\"{}\"", path.replace('%', "%%")),
        );
    }
}

#[cfg(test)]
#[test]
fn ssh_starter_option_text_escapes_only_openssh_syntax() {
    use super::option_text;
    assert_eq!(
        option_text("IdentityFile", r#"/space and "quote"\100%"#).as_deref(),
        Some(r#"IdentityFile="/space and \"quote\"\\100%%""#),
    );
    for path in ["path/${HOME}/key", "path/\n/key"] {
        assert!(option_text("IdentityFile", path).is_none());
    }
}
