//! Names owned by AFT on calls admitted to local-secret helpers.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use super::refusal::Refusal;

/// Match the request gate's ASCII case folding, including the entire git prefix.
pub fn is_reserved(name: &str) -> bool {
    name.eq_ignore_ascii_case("SUDO_ASKPASS")
        || name.eq_ignore_ascii_case("SUDO_PROMPT")
        || name.eq_ignore_ascii_case("SSH_AUTH_SOCK")
        || [
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GIT_TERMINAL_PROMPT",
            "AFT_MANAGED_GIT_PROXY",
        ]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
        || aft_base::bash_env::starts_with_prefix(name, "GIT_CONFIG")
}

/// Check only the caller's map, before configured defaults are merged into it.
pub fn check_request(env: &HashMap<String, String>) -> Result<(), Refusal<'_>> {
    match env.keys().filter(|name| is_reserved(name)).min() {
        Some(name) => Err(Refusal::SecretEnvReserved { name }),
        None => Ok(()),
    }
}

/// Configured helper names are replaced by AFT, not treated as caller overrides.
pub fn retain_for_child(env: &mut BTreeMap<String, String>) {
    env.retain(|name, _| !is_reserved(name));
}

/// Where the ssh agent in Windows listens. It sets no environment variable, and
/// the ssh client in Windows also looks here when `SSH_AUTH_SOCK` is missing.
const WINDOWS_AGENT: &str = r"\\.\pipe\openssh-ssh-agent";

/// Find the user's own ssh agent, which holds the keys AFT may offer to a call.
/// Prefer the user setting, then the daemon's cached agent socket, then the agent
/// in Windows, which may not be running. Neither a repository nor a caller's
/// request may select this agent.
pub fn upstream_agent(user_env: &BTreeMap<String, String>) -> Option<String> {
    user_env
        .get("SSH_AUTH_SOCK")
        .or_else(|| {
            user_env
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("SSH_AUTH_SOCK"))
                .map(|(_, value)| value)
        })
        .cloned()
        .or_else(|| daemon_agent().clone())
        .or_else(|| cfg!(windows).then(|| WINDOWS_AGENT.to_owned()))
}

fn daemon_agent() -> &'static Option<String> {
    static AGENT: OnceLock<Option<String>> = OnceLock::new();
    AGENT.get_or_init(|| std::env::var("SSH_AUTH_SOCK").ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_prefers_user_setting_and_caches_the_daemon_socket() {
        const CHILD: &str = "AFT_LOCAL_SECRET_UPSTREAM_TEST_CHILD";
        const DAEMON: &str = "local-secret-original-daemon-agent";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "local_secret::env_names::tests::upstream_prefers_user_setting_and_caches_the_daemon_socket",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("SSH_AUTH_SOCK", DAEMON)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
                "{output:?}"
            );
            return;
        }
        let _env_lock = aft_base::test_env::process_env_lock();
        let user = BTreeMap::new();
        assert_eq!(upstream_agent(&user).as_deref(), Some(DAEMON));
        // This fresh test process runs only this test, before any AFT threads.
        unsafe { std::env::set_var("SSH_AUTH_SOCK", "local-secret-later-daemon-agent") };
        assert_eq!(upstream_agent(&user).as_deref(), Some(DAEMON));
        let user = BTreeMap::from([("ssh_auth_sock".into(), "user-setting-agent".into())]);
        assert_eq!(upstream_agent(&user).as_deref(), Some("user-setting-agent"));
    }

    #[test]
    fn reserved_names_fold_case_and_cover_the_whole_git_prefix() {
        for name in [
            "SUDO_ASKPASS",
            "sudo_askpass",
            "SUDO_PROMPT",
            "sudo_prompt",
            "SSH_AUTH_SOCK",
            "sSh_AuTh_SoCk",
            "GIT_CONFIG_COUNT",
            "git_config_key_0",
            "Git_Config_Value_0",
            "GIT_CONFIG",
            "git_config_custom",
            "GIT_CONFIG_日本",
            "GIT_ASKPASS",
            "git_askpass",
            "SSH_ASKPASS",
            "ssh_askpass",
            "GIT_TERMINAL_PROMPT",
            "git_terminal_prompt",
            "AFT_MANAGED_GIT_PROXY",
        ] {
            assert!(is_reserved(name), "{name}");
            let env = HashMap::from([(name.into(), "not-in-the-refusal".into())]);
            let refusal = check_request(&env).unwrap_err();
            assert_eq!(refusal.code(), "secret_env_reserved");
            assert_eq!(
                refusal.render(),
                format!("{name} is set by AFT for approved secrets and cannot be passed in `env`; the command did not run.")
            );
        }
        for name in [
            "SUDO_ASKPASS_EXTRA",
            "SSH_AUTH_SOCK_EXTRA",
            "GIT_AUTHOR_NAME",
            "é",
        ] {
            assert!(!is_reserved(name), "{name}");
        }
    }

    #[test]
    fn configured_names_are_removed_without_refusing_or_losing_ordinary_values() {
        let mut env = BTreeMap::from([
            ("SUDO_ASKPASS".into(), "old-helper".into()),
            ("sudo_prompt".into(), "old-prompt".into()),
            ("SSH_AUTH_SOCK".into(), "user-agent".into()),
            ("git_config_key_0".into(), "old-key".into()),
            ("TZ".into(), "UTC".into()),
        ]);
        assert_eq!(upstream_agent(&env).as_deref(), Some("user-agent"));
        retain_for_child(&mut env);
        assert_eq!(env, BTreeMap::from([("TZ".into(), "UTC".into())]));
        let platform = cfg!(windows).then(|| WINDOWS_AGENT.to_owned());
        assert_eq!(upstream_agent(&env), daemon_agent().clone().or(platform));
        // An empty setting names no agent, so it also turns the default off.
        let off = BTreeMap::from([("SSH_AUTH_SOCK".into(), String::new())]);
        assert_eq!(upstream_agent(&off).as_deref(), Some(""));
    }
}
