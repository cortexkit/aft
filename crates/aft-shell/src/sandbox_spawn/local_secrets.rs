use super::*;

impl SpawnPlan {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn fence_sign_in_record(&mut self, control: &Path) -> bool {
        #[cfg(target_os = "macos")]
        use crate::bash_background::secret_handover::SOCKET;
        let control = match control.canonicalize() {
            Ok(control) => control,
            Err(_) => return false,
        };
        match self {
            Self::Prepared { plan, .. } => plan.fence_sign_in_record(&control),
            Self::Launcher { profile, .. }
                if matches!(profile.mode, SandboxMode::Standard | SandboxMode::Strict) =>
            {
                // Disallow a writable ancestor too: renaming it would change
                // the path that Seatbelt checks and the record AFT later reads.
                if profile
                    .write_allow_roots()
                    .into_iter()
                    .chain(profile.writable_files.iter().map(PathBuf::as_path))
                    .any(|grant| control.starts_with(grant) || grant.starts_with(&control))
                {
                    return false;
                }
                #[cfg(target_os = "linux")]
                {
                    // A broad direct Landlock profile cannot subtract a
                    // file from a read grant. Opt in only with an allow-list
                    // that grants neither file nor an ancestor of either.
                    if profile.mode != SandboxMode::Strict
                        || profile
                            .read_allow
                            .iter()
                            .chain(&profile.data_policy.read_allow)
                            .any(|grant| control.starts_with(grant) || grant.starts_with(&control))
                    {
                        return false;
                    }
                }
                #[cfg(target_os = "macos")]
                profile.socket_deny.push(control.join(SOCKET));
                profile.read_deny.push(control.clone());
                profile.write_deny.push(control);
                true
            }
            _ => false,
        }
    }
}

#[cfg(unix)]
impl PreparedTask {
    pub(crate) fn set_key_raised_sandbox(&mut self, raised: bool) {
        self.2 = raised;
    }

    pub(crate) fn set_secret_runtime(
        &self,
        runtime: crate::bash_background::secrets::SharedRuntime,
    ) {
        *self
            .0
            .secret_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(runtime);
    }

    pub(crate) fn secret_runtime(&self) -> Option<crate::bash_background::secrets::SharedRuntime> {
        self.0
            .secret_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn take_secret_runtime(
        &self,
    ) -> Option<crate::bash_background::secrets::SharedRuntime> {
        self.0
            .secret_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// What the sandbox launcher must inherit to announce helper connections.
    /// Open launches connect to listeners directly; saved launchers never get a
    /// new announcement channel.
    #[cfg(target_os = "linux")]
    pub(super) fn helper_channel(&self, profile: &SandboxProfile) -> Option<std::os::fd::OwnedFd> {
        if profile.mode == SandboxMode::Off || self.1 != LauncherWireMode::Current {
            return None;
        }
        if profile.program_door.is_some() {
            let channel = self
                .0
                .program_door_channel
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            return channel.as_ref()?.try_clone().ok();
        }
        let runtime = self.secret_runtime()?;
        let runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
        runtime.agent_channel()
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn helper_channel(&self, _: &SandboxProfile) -> Option<std::os::fd::OwnedFd> {
        None
    }

    #[cfg(target_os = "linux")]
    fn setup_program_door_channel(
        &self,
        profile: &SandboxProfile,
        listener: &crate::local_secret::helper::Listener,
    ) -> Result<(), ()> {
        if self.1 != LauncherWireMode::Current {
            return Err(());
        }
        let mut channel = self
            .0
            .program_door_channel
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if channel.is_some() {
            return Err(());
        }
        let mut destinations = Vec::new();
        let runtime = self.secret_runtime();
        let runtime = runtime
            .as_ref()
            .map(|runtime| runtime.lock().unwrap_or_else(|p| p.into_inner()));
        let mut ssh_listener = None;
        // Keep the same order as SandboxProfile::helper_sockets. Do not assign
        // an index to a socket without the listener that owns it.
        if let Some(socket) = profile
            .local_secret
            .as_ref()
            .and_then(|local| local.helper_socket.as_ref())
        {
            let ssh = runtime
                .as_ref()
                .and_then(|runtime| runtime.ssh_listener())
                .ok_or(())?;
            if ssh.endpoint().canonicalize().as_ref().ok() != Some(socket) {
                return Err(());
            }
            destinations.push(ssh.announced_inbox());
            ssh_listener = Some(ssh);
        }
        destinations.push(listener.announced_inbox());
        let (launcher, copy, stop) =
            crate::local_secret::announced::route_with_copy(destinations).map_err(|_| ())?;
        if let Some(ssh) = ssh_listener {
            // SSH remains slot zero in the launcher's fixed index. The
            // replacement never reinstates the separate program door.
            ssh.retain_routed_channel(copy, stop);
        }
        *channel = Some(launcher);
        Ok(())
    }
}

impl SpawnPlan {
    /// What a piped launch of this plan hands over as [`CHILD_CHANNEL_FD`].
    #[cfg(unix)]
    pub(crate) fn helper_channel(&self) -> Option<std::os::fd::OwnedFd> {
        match self.policy() {
            Self::Launcher { profile, .. } => self.prepared_task()?.helper_channel(profile),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn finish_helper_launch(&self) {
        if !matches!(self.policy(), Self::Launcher { profile, .. } if profile.program_door.is_some())
        {
            return;
        }
        if let Some(task) = self.prepared_task() {
            // Only the launcher should hold this end after spawn. Its exit
            // then closes the receiver, even if a copy of the plan survives.
            task.0
                .program_door_channel
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
        }
    }

    /// The files and folders that a strict sandbox lets the call write. `None` means
    /// that no strict sandbox limits its writes.
    pub(crate) fn local_secret_strict_write_roots(&self) -> Option<Vec<PathBuf>> {
        match self.policy() {
            Self::Launcher { profile, .. } if profile.mode == SandboxMode::Strict => Some(
                profile
                    .write_allow_roots()
                    .into_iter()
                    .chain(profile.writable_files.iter().map(PathBuf::as_path))
                    .chain(profile.data_policy.write_allow.iter().map(PathBuf::as_path))
                    .map(Path::to_path_buf)
                    .collect(),
            ),
            _ => None,
        }
    }

    pub(crate) fn local_secret_strict_trust(&self) -> bool {
        matches!(self.policy(), Self::Launcher { profile, .. }
            if profile.v == crate::sandbox_profile::SANDBOX_PROFILE_VERSION && profile.temp_dir.is_absolute()
                && self.local_secret_strict_write_roots().is_some_and(|roots| roots.iter().all(|path| path.is_absolute())))
    }

    pub(crate) fn local_secret_without_sandbox(&self) -> bool {
        matches!(
            self.policy(),
            Self::Unsandboxed | Self::Host { .. } | Self::Unenforced { .. }
        ) || matches!(self.policy(), Self::Launcher { profile, .. } if profile.mode == SandboxMode::Off)
    }

    /// The ports on this computer that the call's sandbox forbids. Its proxy runs
    /// outside the sandbox and could otherwise open them for the command.
    #[cfg(unix)]
    pub(crate) fn forbidden_loopback_ports(&self) -> Vec<u16> {
        match self.policy() {
            Self::Launcher { profile, .. } => profile.loopback_tcp_connect_deny.clone(),
            _ => Vec::new(),
        }
    }

    /// Every level except Off closes the credential folders, with `~/.ssh` among them.
    pub(crate) fn local_secret_closes_ssh_folder(&self) -> bool {
        matches!(self.policy(), Self::Launcher { profile, .. } if profile.mode != SandboxMode::Off)
    }

    /// Let the call read these files of its control folder, but not change them.
    pub(crate) fn enable_local_secret_files<'a>(
        &mut self,
        files: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), ()> {
        let profile = match self {
            #[cfg(unix)]
            Self::Prepared { plan, .. } => return plan.enable_local_secret_files(files),
            Self::Launcher { profile, .. } => profile,
            _ => return Ok(()),
        };
        for file in files {
            let file = file.canonicalize().map_err(|_| ())?;
            profile.read_allow.push(file.clone());
            profile.data_policy.read_allow.push(file.clone());
            profile.write_deny_nested.push(file.clone());
            // Bubblewrap ignores nested write denies. The other levels hide AFT's
            // storage and show these files in it read-only. Credentials leaves the
            // storage open, so there each file needs its own read-only mount.
            #[cfg(unix)]
            if profile.mode == SandboxMode::Credentials {
                if let Some(mounts) = &mut profile.linux_mounts {
                    mounts.read_only.push(file.clone());
                }
            }
            profile
                .local_secret
                .get_or_insert_with(Default::default)
                .read_only_files
                .push(file);
        }
        Ok(())
    }

    /// Whether AFT can hand a call's sign-ins to this start. A command that the
    /// person let run outside the Windows sandbox starts from a fixed, verified
    /// invocation: its environment can't name the call's proxy or ssh agent. It
    /// runs with the person's own programs and gets nothing from AFT.
    pub(crate) fn takes_local_delivery(&self) -> bool {
        #[cfg(windows)]
        if matches!(self, Self::WindowsHost(_)) {
            return false;
        }
        true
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
            Self::Unsandboxed | Self::Unenforced { .. } | Self::Host { .. } => Ok(()),
            // An approved Windows host escape runs a verified invocation whose
            // environment cannot take the call's proxy or helper; fail closed.
            #[cfg(windows)]
            Self::WindowsHost(_) => Err(()),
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
                    // The announcement table is fixed when the door is registered.
                    if profile.program_door.is_some() {
                        return Err(());
                    }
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
            Self::Unsandboxed | Self::Unenforced { .. } | Self::Host { .. } => Ok(()),
            // An approved Windows host escape runs a verified invocation whose
            // environment cannot take the call's proxy or helper; fail closed.
            #[cfg(windows)]
            Self::WindowsHost(_) => Err(()),
            Self::Refused { .. } => Err(()),
        }
    }

    /// Let the shell read and execute only the task image files made for the door.
    /// The shim reads the executable paths from a manifest; the daemon uses
    /// the paths it kept in memory instead.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn grant_program_door_image(
        &mut self,
        image_dir: &Path,
        files: &[PathBuf],
    ) -> std::io::Result<()> {
        let policy = match self {
            Self::Prepared { plan, .. } => plan.as_mut(),
            policy => policy,
        };
        let Self::Launcher { profile, .. } = policy else {
            return Ok(());
        };
        let image_dir = image_dir.canonicalize()?;
        if !profile.write_deny.contains(&image_dir) {
            profile.write_deny.push(image_dir);
        }
        #[cfg(target_os = "linux")]
        if profile.mode == SandboxMode::Strict {
            return add_linux_payload_read_grants(profile, files).map_err(std::io::Error::other);
        }
        for file in files {
            profile.data_policy.read_files.push(file.canonicalize()?);
        }
        Ok(())
    }

    /// Register the AFT-owned listener, after any SSH helper and before building
    /// launcher arguments. The caller still owns and arms the door listener.
    /// This does not change `SSH_AUTH_SOCK` or add any credential denies.
    #[cfg(unix)]
    pub fn enable_program_door(
        &mut self,
        listener: &crate::local_secret::helper::Listener,
    ) -> Result<(), ()> {
        let (policy, _prepared) = match self {
            Self::Prepared { plan, task } => (plan.as_mut(), Some(task)),
            policy => (policy, None),
        };
        match policy {
            Self::Launcher { profile, .. } if profile.mode != SandboxMode::Off => {
                let socket = listener.endpoint().canonicalize().map_err(|_| ())?;
                if profile.program_door.is_some()
                    || profile.helper_sockets().any(|existing| existing == socket)
                {
                    return Err(());
                }
                #[cfg(target_os = "linux")]
                _prepared
                    .ok_or(())?
                    .setup_program_door_channel(profile, listener)?;
                profile.program_door = Some(crate::sandbox_profile::ProgramDoorProfile {
                    socket,
                    announced_channel: None,
                });
                Ok(())
            }
            Self::Launcher { .. } | Self::Unsandboxed | Self::Unenforced { .. } => Ok(()),
            _ => Err(()),
        }
    }
}

#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
#[doc(hidden)]
pub fn prepare_local_secret_payload_for_test(
    task: &crate::bash_background::persistence::ResolvedTask,
    command: &[u8],
    root: &Path,
    shell: &Path,
    environment: &ChildEnvironment,
) -> Result<PreparedTask, String> {
    prepare_task_payload(
        task,
        command,
        root,
        root,
        &AuthenticatedPrincipal::FirstParty,
        shell,
        environment,
    )
}

/// Names a task's secret runtime clears from the child. A local-delivery
/// runtime replaces only the askpass hooks; a placeholder proxy clears the
/// proxy bypass names it cannot scan.
#[cfg(unix)]
fn secret_runtime_removals(local: bool) -> &'static [&'static str] {
    if local {
        &["GIT_ASKPASS", "SSH_ASKPASS"]
    } else {
        &crate::bash_background::secrets::REMOVE_KEYS
    }
}

/// Apply the prepared task's secret runtime to a piped command.
#[cfg(unix)]
pub(super) fn apply_secret_runtime(
    plan: &SpawnPlan,
    command: &mut Command,
    request_environment: &HashMap<String, String>,
) {
    if let Some(runtime) = plan.prepared_task().and_then(PreparedTask::secret_runtime) {
        let runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
        for key in secret_runtime_removals(runtime.is_local()) {
            command.env_remove(key);
        }
        if runtime.is_local() {
            super::proxy_variables::remove_from_command(plan, command, request_environment);
        }
        runtime.configure_command(command, request_environment);
        // The command's shell reads no startup file, so nothing puts another ssh
        // before the starter. A terminal needs no starter: it never gets a local
        // secret runtime.
        let path = command
            .get_envs()
            .find(|(name, _)| *name == "PATH")
            .and_then(|(_, path)| runtime.path_with_starter(path?));
        if let Some(path) = path {
            command.env("PATH", path);
        }
    }
}

/// Apply the prepared task's secret runtime to a PTY command.
#[cfg(unix)]
pub(super) fn apply_secret_runtime_to_pty(
    plan: &SpawnPlan,
    command: &mut CommandBuilder,
    env: &HashMap<String, String>,
) {
    if let Some(runtime) = plan.prepared_task().and_then(PreparedTask::secret_runtime) {
        let runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
        for key in secret_runtime_removals(runtime.is_local()) {
            command.env_remove(key);
        }
        for (key, value) in runtime.exec_environment_with(env) {
            command.env(key, value);
        }
    }
}
