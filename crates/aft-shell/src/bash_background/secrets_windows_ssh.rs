//! On Windows, make a call and its Git run the ssh client that AFT serves. Git for
//! Windows puts its own ssh first, and that one can't open AFT's agent pipe.

use std::path::Path;

/// The verified ssh client of one admitted call.
pub(crate) struct SshClient {
    path: String,
}

impl SshClient {
    pub(crate) fn new(path: &Path) -> Option<Self> {
        let path = crate::windows_path::normalize_windows_path(path);
        Some(Self {
            path: path.to_str()?.to_owned(),
        })
    }

    /// The variable that names this client for Git's remotes, unless the call
    /// already chooses one. `is_set` must ignore case, as Windows does.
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
}
