//! On Windows, make a call and its Git run the ssh client that AFT serves. Git for
//! Windows puts its own ssh first, and that one can't open AFT's agent pipe.

use std::ffi::OsString;
use std::path::Path;

/// The verified ssh client of one admitted call.
pub(crate) struct SshClient {
    path: String,
    starter: bool,
}

impl SshClient {
    pub(crate) fn new(path: &Path) -> Option<Self> {
        let path = crate::windows_path::normalize_windows_path(path);
        Some(Self {
            path: path.to_str()?.to_owned(),
            starter: false,
        })
    }

    pub(crate) fn for_starter(path: &Path) -> Option<Self> {
        Some(Self {
            starter: true,
            ..Self::new(path)?
        })
    }

    pub(crate) fn prepend_to(&self, path: &mut OsString) {
        if self.starter {
            if let Some(folder) = Path::new(&self.path).parent() {
                if let Ok(joined) = std::env::join_paths(
                    std::iter::once(folder.to_path_buf()).chain(std::env::split_paths(path)),
                ) {
                    *path = joined;
                }
            }
        }
    }

    pub(crate) fn git_variant(&self) -> Option<(&'static str, &'static str)> {
        self.starter.then_some(("GIT_SSH_VARIANT", "ssh"))
    }

    /// Git for Windows prepends its own `bin` folders, so `PATH` alone cannot
    /// select the starter for Git. `is_set` must ignore case, as Windows does.
    ///
    /// Git lets `core.sshCommand` win over `GIT_SSH`, but not over
    /// `GIT_SSH_COMMAND`, so this keeps the user's own configuration working.
    pub(crate) fn git_variable(&self, is_set: impl Fn(&str) -> bool) -> Option<(String, String)> {
        (!is_set("GIT_SSH") && !is_set("GIT_SSH_COMMAND"))
            .then(|| ("GIT_SSH".to_owned(), self.path.clone()))
    }

    /// This client's folder as an entry for Git Bash's `PATH`. Git Bash puts its
    /// own programs first when it starts, so only the command itself can add it.
    pub(crate) fn bash_path_entry(&self) -> Option<String> {
        let (folder, _) = self.path.rsplit_once('\\')?;
        let (drive, rest) = folder.split_once(':')?;
        let drive = drive.chars().next().filter(|_| drive.len() == 1)?;
        Some(format!(
            "/{}{}",
            drive.to_ascii_lowercase(),
            rest.replace('\\', "/")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_client() -> SshClient {
        SshClient::new(Path::new(r"\\?\C:\Windows\System32\OpenSSH\ssh.exe")).unwrap()
    }

    #[test]
    fn local_secret_ssh_client_is_named_for_git_unless_the_call_names_one() {
        let client = windows_client();
        assert_eq!(
            client.git_variable(|_| false),
            Some((
                "GIT_SSH".into(),
                r"C:\Windows\System32\OpenSSH\ssh.exe".into()
            ))
        );
        for own in ["GIT_SSH", "GIT_SSH_COMMAND"] {
            assert_eq!(client.git_variable(|name| name == own), None, "{own}");
        }
    }

    #[test]
    fn local_secret_ssh_client_folder_becomes_a_git_bash_path_entry() {
        assert_eq!(
            windows_client().bash_path_entry().as_deref(),
            Some("/c/Windows/System32/OpenSSH")
        );
        let network = SshClient::new(Path::new(r"\\server\share\ssh.exe")).unwrap();
        assert_eq!(network.bash_path_entry(), None);
    }

    #[test]
    fn local_secret_ssh_starter_selects_the_git_ssh_variant() {
        let client = SshClient::for_starter(Path::new(r"C:\AFT state\bin\ssh.exe")).unwrap();
        assert_eq!(client.git_variant(), Some(("GIT_SSH_VARIANT", "ssh")));
        assert_eq!(
            client.git_variable(|_| false).unwrap().1,
            r"C:\AFT state\bin\ssh.exe"
        );
        assert!(client
            .git_variable(|name| name == "GIT_SSH_COMMAND")
            .is_none());
    }

    #[cfg(windows)]
    #[test]
    fn local_secret_ssh_starter_comes_before_every_other_program() {
        let client = SshClient::for_starter(Path::new(r"C:\AFT state\bin\ssh.exe")).unwrap();
        let mut path = OsString::from(r"C:\Program Files\Git\usr\bin");
        client.prepend_to(&mut path);
        assert_eq!(
            std::env::split_paths(&path).next().unwrap(),
            Path::new(r"C:\AFT state\bin")
        );
    }
}
