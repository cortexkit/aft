//! Replay one approved shell invocation as an ordinary Windows process, outside the sandbox.

use super::*;

fn invocation_digest(attempt: &HostEscalationAttempt) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hash_field(&mut hasher, b"aft-windows-host-invocation-v1");
    hash_field(&mut hasher, &attempt.command);
    hash_field(&mut hasher, attempt.cwd.as_os_str().as_encoded_bytes());
    hash_field(
        &mut hasher,
        attempt.shell_path.as_os_str().as_encoded_bytes(),
    );
    for (name, value) in &attempt.environment {
        hash_field(&mut hasher, name.as_encoded_bytes());
        hash_field(&mut hasher, value.as_encoded_bytes());
    }
    hasher.finalize()
}

fn verify_invocation(
    digest: blake3::Hash,
    attempt: &HostEscalationAttempt,
) -> Result<&str, EscalationRefusal> {
    if digest != invocation_digest(attempt) {
        return Err(EscalationRefusal::DigestMismatch);
    }
    std::str::from_utf8(&attempt.command).map_err(|_| EscalationRefusal::DigestMismatch)
}

#[cfg(windows)]
mod launch;
#[cfg(windows)]
pub use launch::run_from_stdin;
#[cfg(windows)]
pub(crate) use launch::spawn_supervisor;

#[cfg(windows)]
mod grants;
#[cfg(windows)]
pub(super) use grants::resolve;
#[cfg(windows)]
pub use grants::{mint, pinned_shell, prepare_environment, resolve_shell, PinnedShell};
#[cfg(windows)]
pub use launch::VerifiedInvocation;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_spawn_windows_host_invocation_matches_only_approved_bytes() {
        let original = HostEscalationAttempt {
            grant_id: "esc_test".into(),
            command: b"echo original".to_vec(),
            root: PathBuf::from("project"),
            cwd: PathBuf::from("project/workdir"),
            shell_path: PathBuf::from("tools/pwsh.exe"),
            environment: [("PATH".into(), "shims;tools".into())].into(),
        };
        let digest = invocation_digest(&original);
        assert_eq!(verify_invocation(digest, &original), Ok("echo original"));

        let mut command = original.clone();
        command.command.push(b'\n');
        let mut cwd = original.clone();
        cwd.cwd.push("subdir");
        let mut shell = original.clone();
        shell.shell_path.set_file_name("another.exe");
        let mut environment = original;
        environment
            .environment
            .insert("PATH".into(), "tools".into());
        for changed in [command, cwd, shell, environment] {
            assert_eq!(
                verify_invocation(digest, &changed),
                Err(EscalationRefusal::DigestMismatch)
            );
        }
    }
}
