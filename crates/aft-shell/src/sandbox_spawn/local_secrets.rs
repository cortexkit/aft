use super::*;

#[cfg(unix)]
impl PreparedTask {
    pub(crate) fn take_secret_runtime(
        &self,
    ) -> Option<crate::bash_background::secrets::SharedRuntime> {
        self.0
            .secret_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

impl SpawnPlan {
    pub(crate) fn local_secret_writable_roots(&self) -> Vec<PathBuf> {
        match self.policy() {
            Self::Launcher { profile, .. } => {
                if profile.mode != SandboxMode::Strict {
                    return vec![PathBuf::from("/")];
                }
                profile
                    .write_allow_roots()
                    .into_iter()
                    .chain(profile.writable_files.iter().map(PathBuf::as_path))
                    .chain(profile.data_policy.write_allow.iter().map(PathBuf::as_path))
                    .map(Path::to_path_buf)
                    .collect()
            }
            _ => vec![PathBuf::from("/")],
        }
    }

    pub(crate) fn local_secret_strict_trust(&self) -> bool {
        matches!(self.policy(), Self::Launcher { profile, .. }
            if profile.v == crate::sandbox_profile::SANDBOX_PROFILE_VERSION && profile.mode == SandboxMode::Strict && profile.temp_dir.is_absolute()
                && self.local_secret_writable_roots().iter().all(|path| path.is_absolute()))
    }

    pub(crate) fn local_secret_without_sandbox(&self) -> bool {
        matches!(
            self.policy(),
            Self::Unsandboxed | Self::Host { .. } | Self::RelaxedUnenforced
        ) || matches!(self.policy(), Self::Launcher { profile, .. } if profile.mode == SandboxMode::Off)
    }

    pub(crate) fn enable_local_secret_proxy(&mut self, port: u16, bundle: &Path) -> Result<(), ()> {
        #[cfg(not(unix))]
        let _ = port;
        match self {
            #[cfg(unix)]
            Self::Prepared { plan, .. } => plan.enable_local_secret_proxy(port, bundle),
            Self::Launcher { .. } => {
                let bundle = bundle.canonicalize().map_err(|_| ())?;
                if port == 0 || !bundle.is_file() {
                    return Err(());
                }
                #[cfg(unix)]
                self.enable_secret_proxy(port)?;
                if let Self::Launcher { profile, .. } = self {
                    profile.read_allow.push(bundle.clone());
                    profile.data_policy.read_allow.push(bundle.clone());
                    profile.write_deny_nested.push(bundle.clone());
                    profile
                        .local_secret
                        .get_or_insert_with(Default::default)
                        .proxy = Some(crate::sandbox_profile::LocalSecretProxy {
                        port,
                        ca_bundle: bundle,
                    });
                }
                Ok(())
            }
            Self::Unsandboxed | Self::RelaxedUnenforced | Self::Host { .. } => Ok(()),
            Self::Refused { .. } => Err(()),
        }
    }

    /// Register only the listener AFT created for this call, before serializing
    /// the launch profile. Environment variables cannot authorize a socket.
    pub fn enable_local_secret_helper(
        &mut self,
        listener: &crate::local_secret::helper::Listener,
    ) -> Result<(), ()> {
        match self {
            #[cfg(unix)]
            Self::Prepared { plan, .. } => plan.enable_local_secret_helper(listener),
            Self::Launcher { profile, .. } => {
                #[cfg(unix)]
                {
                    let socket = listener.endpoint().canonicalize().map_err(|_| ())?;
                    profile
                        .local_secret
                        .get_or_insert_with(Default::default)
                        .helper_socket = Some(socket);
                    // This is the daemon's upstream agent, not the call's env map.
                    // Relaxed profiles do not otherwise inventory agent sockets.
                    if let Some(upstream) =
                        std::env::var_os("SSH_AUTH_SOCK").filter(|v| !v.is_empty())
                    {
                        let upstream = PathBuf::from(upstream);
                        if !profile.socket_deny.contains(&upstream) {
                            profile.socket_deny.push(upstream);
                        }
                    }
                }
                #[cfg(not(unix))]
                let _ = (profile, listener);
                Ok(())
            }
            Self::Unsandboxed | Self::RelaxedUnenforced | Self::Host { .. } => Ok(()),
            Self::Refused { .. } => Err(()),
        }
    }
}
