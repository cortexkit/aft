//! Uses the installed Git and only the user's system and global configuration.

use crate::local_secret::approval::{ApprovalFuture, Credential, CredentialHelper};
use crate::local_secret::statement::ProxyTarget;
use crate::local_secret::trusted_binary::{verify_source_git, TrustedBinary};
use crate::sandbox_spawn::SpawnPlan;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

#[derive(Clone)]
pub(crate) struct SourceGit {
    image: TrustedBinary,
    plan: SpawnPlan,
}

impl SourceGit {
    pub(crate) fn select(caller_git: &TrustedBinary, plan: SpawnPlan) -> Option<Self> {
        #[cfg(target_os = "macos")]
        let fallback = Some(Path::new("/Library/Developer/CommandLineTools/usr/bin/git"));
        #[cfg(target_os = "linux")]
        let fallback = Some(Path::new("/usr/bin/git"));
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let fallback = None;
        Self::select_with_fallback(caller_git, plan, fallback)
    }

    fn select_with_fallback(
        caller_git: &TrustedBinary,
        plan: SpawnPlan,
        fallback: Option<&Path>,
    ) -> Option<Self> {
        let image = Self::verify(caller_git.path(), &plan)
            .filter(|image| image.identity() == caller_git.identity())
            .or_else(|| {
                if plan.local_secret_without_sandbox() {
                    return None;
                }
                Self::verify(fallback?, &plan)
            })?;
        Some(Self { image, plan })
    }

    fn verify(path: &Path, plan: &SpawnPlan) -> Option<TrustedBinary> {
        #[cfg(unix)]
        let uid = unsafe { libc::geteuid() };
        #[cfg(not(unix))]
        let uid = 0;
        verify_source_git(path, uid, plan).ok()
    }

    fn recheck(&self) -> bool {
        Self::verify(self.image.path(), &self.plan)
            .is_some_and(|image| image.identity() == self.image.identity())
    }
}

pub(crate) struct GitHelper {
    source_git: SourceGit,
    directory: PrivateDir,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    configured: bool,
}

struct PrivateDir(std::path::PathBuf);
impl PrivateDir {
    fn new_in(parent: &std::path::Path) -> std::io::Result<Self> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| std::io::Error::other("git probe directory unavailable"))?;
        let name =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, random);
        let path = parent.canonicalize()?.join(format!("aft-git-{name}"));
        #[cfg(unix)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
struct ProbeGroup(u32);
#[cfg(unix)]
impl Drop for ProbeGroup {
    fn drop(&mut self) {
        // Also stop helper descendants when an approval is cancelled or the
        // runtime stops, not only when the explicit probe deadline fires.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

impl GitHelper {
    pub(crate) fn new(source_git: SourceGit) -> Option<Self> {
        #[cfg(unix)]
        let temp_root = crate::local_secret::helper::local_secret_temp_root().ok()?;
        #[cfg(not(unix))]
        let temp_root = std::env::temp_dir();
        let directory = PrivateDir::new_in(&temp_root).ok()?;
        // These are the daemon's values, never the calling shell's environment.
        let environment = [
            "HOME",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "XDG_CONFIG_HOME",
            "PATH",
            "SystemRoot",
            "WINDIR",
            "LOCALAPPDATA",
            "APPDATA",
        ]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name.into(), value)))
        .collect();
        Some(Self {
            source_git,
            directory,
            environment,
            configured: false,
        })
    }

    fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(self.source_git.image.path());
        command.env_clear().envs(self.environment.iter().cloned())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            // Git ignores a ceiling equal to its working directory. Put the
            // ceiling at the parent of the empty private directory so no
            // enclosing repository can supply a credential helper.
            .env("GIT_CEILING_DIRECTORIES", self.directory.path().parent().unwrap())
            .current_dir(self.directory.path())
            .args(["-c", "core.askPass=", "-c", "credential.interactive=false"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str], input: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        // Use raw bounded bytes, not a text-output helper: a token is not
        // necessarily UTF-8, and a hung or prompting helper is just no answer.
        let mut command = self.command();
        command.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.as_std_mut().process_group(0);
        }
        if !self.source_git.recheck() {
            return None;
        }
        let mut child = crate::process_spawn::spawn_tokio(&mut command).ok()?;
        #[cfg(unix)]
        let _group = ProbeGroup(child.id()?);
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let exchange = async {
            stdin.write_all(input).await.ok()?;
            drop(stdin);
            let mut bytes = Zeroizing::new(Vec::new());
            let maximum = 16 * 1024;
            stdout
                .take(maximum + 1)
                .read_to_end(&mut bytes)
                .await
                .ok()?;
            if bytes.len() as u64 > maximum {
                return None;
            }
            child.wait().await.ok()?.success().then_some(bytes)
        };
        match tokio::time::timeout(Duration::from_secs(2), exchange).await {
            Ok(Some(bytes)) => Some(bytes),
            _ => {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    }
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            }
        }
    }

    pub(crate) async fn discover(mut self, host: &str, path: &str) -> Self {
        let url = format!("https://{host}/{path}");
        for scope in ["--system", "--global"] {
            if let Some(output) = self
                .run(
                    &[
                        "config",
                        scope,
                        "--includes",
                        "--get-urlmatch",
                        "credential.helper",
                        &url,
                    ],
                    b"",
                )
                .await
            {
                for line in output
                    .strip_suffix(b"\n")
                    .unwrap_or(&output)
                    .split(|b| *b == b'\n')
                {
                    // An empty helper entry resets all earlier helper entries.
                    self.configured = !line.is_empty();
                }
            }
        }
        self
    }
}

impl CredentialHelper for GitHelper {
    fn configured(&self) -> bool {
        self.configured
    }

    fn fill<'a>(
        &'a self,
        target: &'a ProxyTarget,
        credential_path: &'a str,
    ) -> ApprovalFuture<'a, Option<Credential>> {
        Box::pin(async move {
            // Git applies credential.useHttpPath itself, from system/global
            // config only, and removes this path before invoking a host helper.
            let input = Zeroizing::new(format!(
                "protocol=https\nhost={}\npath={}\n\n",
                target.host, credential_path
            ));
            let Some(output) = self.run(&["credential", "fill"], input.as_bytes()).await else {
                return Ok(None);
            };
            let mut username = None;
            let mut password = None;
            for line in output.split(|b| *b == b'\n') {
                if let Some(value) = line.strip_prefix(b"username=") {
                    username = Some(Zeroizing::new(value.to_vec()));
                }
                if let Some(value) = line.strip_prefix(b"password=") {
                    password = Some(Zeroizing::new(value.to_vec()));
                }
            }
            Ok(match (username, password) {
                (Some(username), Some(password))
                    if !username.is_empty() && !password.is_empty() =>
                {
                    Some(Credential {
                        username,
                        password: crate::secret::vault::Material::new(password.to_vec()),
                    })
                }
                _ => None,
            })
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::local_secret::refusal::Program;
    use crate::sandbox_spawn::SpawnPlan;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(script: &str, use_path: bool) -> (GitHelper, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("helper");
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.path().join("global");
        std::fs::write(
            &config,
            format!(
                "[credential]\n helper = !'{}'\n useHttpPath = {}\n",
                helper.display(),
                use_path
            ),
        )
        .unwrap();
        let git = crate::local_secret::trusted_binary::verify_path_for_plan(
            std::path::Path::new("/usr/bin/git"),
            unsafe { libc::geteuid() },
            &SpawnPlan::Unsandboxed,
            Program::Git,
        )
        .unwrap();
        let environment: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![
            ("HOME".into(), root.path().into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("GIT_CONFIG_GLOBAL".into(), config.into()),
            ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
        ];
        // On macOS /usr/bin/git is the xcrun shim. With a cold xcrun cache
        // (fresh CI hosts), its first lookup can outlast the probe's 2-second
        // limit, and a run killed at the limit never fills the cache, so every
        // probe would time out. Run git once to completion in the probe's
        // environment so the timed probes below measure AFT, not that lookup.
        #[cfg(target_os = "macos")]
        {
            use crate::process_spawn::CommandExt as _;
            let warmed = std::process::Command::new(git.path())
                .env_clear()
                .envs(environment.iter().cloned())
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output_locked()
                .unwrap();
            assert!(warmed.status.success(), "{warmed:?}");
        }
        let mut probe =
            GitHelper::new(SourceGit::select(&git, SpawnPlan::Unsandboxed).unwrap()).unwrap();
        probe.environment = environment;
        (probe, root)
    }

    #[tokio::test]
    async fn git_source_a_clean_fill_keeps_git_path_only_with_use_http_path() {
        for use_path in [false, true] {
            let (mut probe, root) = fixture("#!/bin/sh\n[ \"$1\" = get ] || exit 91\n[ \"$GIT_TERMINAL_PROMPT\" = 0 ] || exit 92\n[ \"$GCM_INTERACTIVE\" = never ] || exit 93\n[ -z \"${GIT_CONFIG_COUNT}${GIT_ASKPASS}${LD_PRELOAD}\" ] || exit 94\ncat > \"$HOME/input\"\nprintf 'username=alice\\npassword=saved-token\\n'\n", use_path);
            // Do not use the repository-configured helper as the user's saved
            // credential source. The probe runs in its own working directory.
            probe.directory = PrivateDir::new_in(root.path()).unwrap();
            let repository = root.path().join(".git");
            std::fs::create_dir_all(repository.join("objects")).unwrap();
            std::fs::create_dir_all(repository.join("refs")).unwrap();
            std::fs::write(repository.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(
                repository.join("config"),
                format!(
                    "[credential]\n helper =\n helper = !touch '{}'\n",
                    root.path().join("forbidden-marker").display()
                ),
            )
            .unwrap();
            let probe = probe.discover("example.test", "org/repo.git").await;
            assert!(probe.configured());
            assert!(
                !root.path().join("input").exists(),
                "discover ran a credential helper"
            );
            let target = ProxyTarget {
                host: "example.test".into(),
                path: "org/repo".into(),
            };
            let credential = probe
                .fill(&target, "org/repo.git")
                .await
                .unwrap()
                .expect("clean approved helper must answer");
            assert_eq!(credential.password.expose(), b"saved-token");
            let input = std::fs::read_to_string(root.path().join("input")).unwrap();
            assert_eq!(input.contains("path=org/repo.git\n"), use_path, "{input}");
            assert!(input.contains("host=example.test\n"));
            assert!(!root.path().join("forbidden-marker").exists());
        }
    }

    #[tokio::test]
    async fn git_source_a_empty_prompting_and_timed_out_helpers_give_no_answer() {
        for script in [
            "#!/bin/sh\ncat >/dev/null\nexit 0\n",
            "#!/bin/sh\ncat >/dev/null\nprintf 'username=alice\\n'\n",
            "#!/bin/sh\ncat >/dev/null\nsleep 30\n",
        ] {
            let (probe, _root) = fixture(script, false);
            let probe = probe.discover("example.test", "org/repo.git").await;
            assert!(probe.configured());
            assert!(probe
                .fill(
                    &ProxyTarget {
                        host: "example.test".into(),
                        path: "org/repo".into()
                    },
                    "org/repo.git"
                )
                .await
                .unwrap()
                .is_none());
        }
    }

    #[tokio::test]
    async fn git_source_a_no_configured_helper_skips_source_a() {
        let (probe, root) = fixture("#!/bin/sh\nexit 99\n", false);
        std::fs::write(root.path().join("global"), "[credential]\n helper =\n").unwrap();
        let probe = probe.discover("example.test", "org/repo.git").await;
        assert!(!probe.configured());
    }
}
