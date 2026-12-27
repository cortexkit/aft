use super::*;
use crate::lsp::registry::{managed_lsp_binary, project_lsp_binary};
use aft_base::lsp_install_state::PathProgram;

pub(super) struct PathStart {
    installer: InstallerStateHandle,
    program: PathProgram,
    fallback: Option<(PathBuf, Vec<String>)>,
}

fn path_lsp_binary(binary: &str) -> Option<PathBuf> {
    #[cfg(all(test, unix))]
    if let Some(path) = tests::PATH_PROGRAM.with(|program| program.borrow().clone()) {
        return Some(path);
    }
    crate::lsp::registry::path_lsp_binary(binary)
}

impl LspManager {
    pub(super) fn resolve_binary(
        &self,
        def: &ServerDef,
        root: &Path,
        config: &Config,
        folders: &[PathBuf],
        excluded: Option<&Path>,
    ) -> Result<PathBuf, LspError> {
        if let Some(path) = self.binary_overrides.get(&def.kind).or_else(|| {
            matches!(def.kind, ServerKind::TypeScript(_))
                .then(|| self.binary_overrides.get(&ServerKind::TypeScript(None)))
                .flatten()
        }) {
            if path.exists() {
                return confined_start::outside(excluded, &def.binary, path.clone());
            }
            return Err(LspError::NotFound(format!(
                "override binary for {:?} not found: {}",
                def.kind,
                path.display()
            )));
        }

        if let Some(path) = env_binary_override(&def.kind) {
            if path.exists() {
                return confined_start::outside(excluded, &def.binary, path);
            }
            return Err(LspError::NotFound(format!(
                "environment override binary for {:?} not found: {}",
                def.kind,
                path.display()
            )));
        }

        if let Some(folder) = excluded {
            let allowed = |path: &Path| !crate::lsp::server_start::lies_in(path, folder);
            if let Some(path) =
                resolve_server_binary_where(def, Some(root), config, folders, &allowed)
            {
                return Ok(path);
            }
        }
        // Only a program inside the excluded folder gets here with one.
        resolve_server_binary(def, Some(root), config, folders)
            .ok_or_else(|| binary_not_found(def))
            .and_then(|path| confined_start::outside(excluded, &def.binary, path))
    }

    pub(super) fn resolve_path_first(
        &self,
        def: &ServerDef,
        config: &Config,
        folders: &[PathBuf],
        excluded: Option<&Path>,
    ) -> Result<(PathBuf, Option<PathStart>), LspError> {
        let allowed = |path: &Path| {
            !excluded.is_some_and(|folder| crate::lsp::server_start::lies_in(path, folder))
        };
        let project_root = config.project_root.as_deref();
        if let Some(local) = project_lsp_binary(&def.binary, project_root, &allowed) {
            return Ok((local, None));
        }
        let managed = managed_lsp_binary(&def.binary, folders, &allowed);
        if let Some(path) = path_lsp_binary(&def.binary).filter(|path| allowed(path)) {
            if let Some(program) = PathProgram::read(path.clone()) {
                if self.installer.failed_path_program(&def.binary).as_ref() != Some(&program) {
                    let fallback = managed.filter(|binary| *binary != path).map(|binary| {
                        let args = def.spawn_args_for_binary(&binary);
                        (binary, args)
                    });
                    return Ok((
                        path,
                        Some(PathStart {
                            installer: self.installer.clone(),
                            program,
                            fallback,
                        }),
                    ));
                }
            } else if managed.is_none() {
                // If the program disappears between lookup and stat, spawning
                // it still gives the ordinary launch error.
                return Ok((path, None));
            }
        }
        if let Some(binary) = managed {
            return Ok((binary, None));
        }
        // What is left with an excluded folder lies inside it.
        match project_lsp_binary(&def.binary, project_root, &|_| true)
            .or_else(|| path_lsp_binary(&def.binary))
            .filter(|_| excluded.is_some())
        {
            Some(path) => {
                confined_start::outside(excluded, &def.binary, path).map(|path| (path, None))
            }
            None => Err(binary_not_found(def)),
        }
    }

    pub(super) fn failed_path_program_changed(
        &self,
        key: &ServerKey,
        installer: &InstallerSnapshot,
    ) -> bool {
        let binary = match key.kind {
            ServerKind::Clangd => "clangd",
            ServerKind::LuaLs => "lua-language-server",
            ServerKind::Zls => "zls",
            ServerKind::Tinymist => "tinymist",
            ServerKind::Texlab => "texlab",
            _ => return false,
        };
        installer.path_first_binaries.contains(binary)
            && self
                .installer
                .failed_path_program(binary)
                .is_some_and(|failed| {
                    path_lsp_binary(binary)
                        .and_then(PathProgram::read)
                        .is_some_and(|program| program != failed)
                })
    }
}

impl PreparedSpawn {
    pub(super) fn run(
        mut self,
        initialize_timeout: Option<Duration>,
    ) -> Result<LspClient, SpawnFailure> {
        let first = self.run_once(initialize_timeout);
        let (Some(path), Err(failure)) = (self.path_start.take(), &first) else {
            return first;
        };
        if matches!(
            failure,
            SpawnFailure::NotStarted {
                error: LspError::ProjectClosed,
                ..
            }
        ) || self
            .start_signal
            .as_ref()
            .is_some_and(|signal| signal.cancelled.load(std::sync::atomic::Ordering::Acquire))
        {
            return first;
        }
        // A server that was only too slow, for example on a busy computer, is
        // tried again at the next start.
        let too_slow = matches!(
            failure,
            SpawnFailure::Initialize {
                durability: FailureDurability::InitializeTimeout,
                ..
            }
        );
        // A worker's sandbox may be why it failed. The same program can work
        // for the person.
        if !too_slow && self.confined.is_none() {
            path.installer
                .record_path_failure(&self.binary_name, path.program);
        }
        let Some((binary, args)) = path.fallback else {
            return first;
        };
        match failure {
            SpawnFailure::NotStarted { exit_log_line, .. } => {
                tracing::info!(error = %exit_log_line,
                "language server on PATH could not start; trying the fallback")
            }
            SpawnFailure::Initialize { report, .. } => {
                report.log_exit("initialize_failed", "initialize failed");
            }
        }
        // Keep the reservation but give the fallback its own reader identity.
        // Queued diagnostics and other events from the first process do not
        // describe the replacement's documents.
        self.instance = ServerInstanceId::next();
        if let Some(signal) = &self.start_signal {
            *signal.fallback_instance.lock() = Some(self.instance);
        }
        self.binary = binary;
        self.args = args;
        self.run_once(initialize_timeout)
    }
}

fn binary_not_found(def: &ServerDef) -> LspError {
    let searched = if matches!(def.kind, ServerKind::Python | ServerKind::Ty) {
        "the workspace virtualenv, node_modules/.bin, managed installs, or PATH"
    } else {
        "node_modules/.bin, managed installs, or PATH"
    };
    LspError::NotFound(format!(
        "language server binary '{}' not found in {searched}",
        def.binary
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{cell::RefCell, fs, os::unix::fs::PermissionsExt};

    // Replace PATH lookup for this test thread without changing the environment
    // of parallel LSP tests or any of the spawned servers.
    thread_local! {
        pub(super) static PATH_PROGRAM: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    #[test]
    fn path_start_falls_back_after_spawn_and_initialize_failures_until_file_changes() {
        for (kind, script) in [
            (ServerKind::Clangd, "#!/missing-aft-test-interpreter\n"),
            (ServerKind::LuaLs, "#!/bin/sh\nexit 1\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let def = crate::lsp::registry::builtin_servers()
                .into_iter()
                .find(|def| def.kind == kind)
                .unwrap();
            let on_path = root.join(&def.binary);
            fs::write(&on_path, script).unwrap();
            fs::set_permissions(&on_path, fs::Permissions::from_mode(0o755)).unwrap();
            PATH_PROGRAM.set(Some(on_path.clone()));
            let managed = root.join("managed");
            fs::create_dir(&managed).unwrap();
            let good = crate::fake_lsp_test_helper::fake_server_binary();
            std::os::unix::fs::symlink(&good, managed.join(&def.binary)).unwrap();
            let config = Config {
                project_root: Some(root.into()),
                ..Config::default()
            };
            let mut snapshot = InstallerSnapshot {
                folders: vec![managed.clone()],
                path_first_binaries: HashSet::from([def.binary.clone()]),
                ..InstallerSnapshot::default()
            };
            let mut manager =
                LspManager::with_installer_state(InstallerStateHandle::fixed(snapshot.clone()));
            let file = root.join("example");
            let try_spawn = |manager: &mut LspManager, snapshot: &InstallerSnapshot| {
                manager
                    .prepare_spawn_with_installer(
                        &def,
                        root,
                        &file,
                        &config,
                        snapshot,
                        ServerStart::Person,
                    )
                    .unwrap()
            };
            let prepared = try_spawn(&mut manager, &snapshot);
            assert_eq!(prepared.binary, on_path);
            let original_reader = prepared.instance;
            let client = prepared
                .run(Some(Duration::from_secs(5)))
                .ok()
                .expect("managed server starts in the same reservation");
            assert_ne!(client.instance, original_reader);
            drop(client);
            assert_eq!(
                try_spawn(&mut manager, &snapshot).binary,
                managed.join(&def.binary)
            );

            fs::write(&on_path, format!("{script}\n# changed size\n")).unwrap();
            assert_eq!(try_spawn(&mut manager, &snapshot).binary, on_path);

            snapshot.path_first_binaries.clear();
            assert_eq!(
                try_spawn(&mut manager, &snapshot).binary,
                managed.join(&def.binary)
            );
            snapshot.path_first_binaries.insert(def.binary.clone());
            let local = root.join("node_modules/.bin");
            fs::create_dir_all(&local).unwrap();
            let local = local.join(&def.binary);
            std::os::unix::fs::symlink(&good, &local).unwrap();
            assert_eq!(try_spawn(&mut manager, &snapshot).binary, local);
        }
        PATH_PROGRAM.set(None);
    }
}
