//! What changes about a server's start when a worker caused it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    initialization_options_for_spawn, isolate_rust_build_dir, rust_initialization_options, Config,
    LspError, ServerDef, ServerKind, ServerSandbox, ServerStart,
};
use crate::lsp::client::{server_environment, ServerConfinement};
use crate::lsp::server_start::{lies_in, program_in_checkout_reason, sandbox_reason, ServerLaunch};

/// The worker's side of one prepared start.
pub(super) struct Confined {
    pub(super) sandbox: Arc<dyn ServerSandbox>,
    /// The checkout, when its programs must not run (see
    /// [`ServerSandbox::excluded_programs`]).
    pub(super) excluded: Option<PathBuf>,
    /// The folders of the servers that AFT installed.
    installed: Vec<PathBuf>,
}

/// Refuse a program that lies inside `excluded`.
pub(super) fn outside(
    excluded: Option<&Path>,
    name: &str,
    program: PathBuf,
) -> Result<PathBuf, LspError> {
    match excluded {
        Some(folder) if lies_in(&program, folder) => Err(LspError::ServerNotReady(
            program_in_checkout_reason(name, &program),
        )),
        _ => Ok(program),
    }
}

impl Confined {
    pub(super) fn new(caller: ServerStart, folders: &[PathBuf]) -> Option<Self> {
        let ServerStart::Confined(sandbox) = caller else {
            return None;
        };
        Some(Self {
            excluded: sandbox
                .excluded_programs()
                .map(|folder| crate::path_identity::canonicalize_normalized(&folder)),
            sandbox,
            installed: folders
                .iter()
                .map(|folder| package_folder(folder))
                .collect(),
        })
    }

    /// The options of a worker's server. This runs under the manager lock and
    /// outside the sandbox, so it must not run a program: the Cargo lookup
    /// follows in [`Self::finish_options`].
    pub(super) fn initialization_options(
        &self,
        def: &ServerDef,
        source_file: &Path,
        root: &Path,
        config: &Config,
    ) -> Result<Option<serde_json::Value>, LspError> {
        crate::lsp::check_lsp_initialization_options(config, def.kind.id_str())?;
        if def.kind == ServerKind::Rust {
            return Ok(Some(rust_initialization_options(def)));
        }
        let mut options = initialization_options_for_spawn(def, source_file, root, config)?;
        if def.kind == ServerKind::SourceKit && self.excluded.is_none() {
            // AFT's own index folder lies in its private storage, which the
            // sandbox closes. Without one, SourceKit uses the package's
            // `.build` folder.
            crate::lsp::sourcekit::use_package_scratch(def, options.as_mut());
        }
        if let Some(tsdk) = options
            .as_ref()
            .filter(|_| def.kind == ServerKind::Astro)
            .and_then(|options| options.pointer("/typescript/tsdk"))
            .and_then(serde_json::Value::as_str)
        {
            outside(
                self.excluded.as_deref(),
                "TypeScript",
                Path::new(tsdk).join("typescript.js"),
            )?;
        }
        Ok(options)
    }

    /// The part of the options and variables that needs a program or depends
    /// on whether rust-analyzer may use Cargo.
    pub(super) fn finish_options(
        &self,
        kind: &ServerKind,
        cargo_off: bool,
        root: &Path,
        env: &mut HashMap<String, String>,
        options: &mut Option<serde_json::Value>,
    ) {
        if self.excluded.is_some() {
            // The command interpreter of Windows looks for a program in the
            // working directory first, which is the checkout.
            env.insert("NoDefaultCurrentDirectoryInExePath".into(), "1".into());
        } else if *kind == ServerKind::Rust && !cargo_off {
            if let Some(options) = options {
                isolate_rust_build_dir(env, root, options, Some(self.sandbox.as_ref()));
            }
        }
    }

    /// The error of a server that ended or gave no answer during its start.
    /// Under a sandbox, the sandbox may be the cause, so the reason names it.
    pub(super) fn not_ready(confined: Option<&Self>, name: &str, reason: String) -> LspError {
        LspError::ServerNotReady(match confined {
            Some(confined) if confined.excluded.is_none() => sandbox_reason(name, &reason),
            _ => reason,
        })
    }

    /// Put the server into the sandbox. An error stops the start; there is no
    /// way back to an ordinary process.
    pub(super) fn confinement(
        &self,
        kind: &ServerKind,
        name: &str,
        binary: &Path,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<ServerConfinement, LspError> {
        let launch = self
            .sandbox
            .confine(&ServerLaunch {
                program: binary.as_os_str(),
                args,
                env: &server_environment(kind, env),
                reads: &self.installed,
            })
            .map_err(|cause| LspError::SandboxUnavailable(sandbox_reason(name, &cause)))?;
        Ok(ServerConfinement {
            launch,
            excluded: self.excluded.clone(),
        })
    }
}

/// The whole installed package that `folder` (its folder of programs) belongs
/// to: the entry right below AFT's `lsp-packages` or `lsp-binaries`.
fn package_folder(folder: &Path) -> PathBuf {
    folder
        .ancestors()
        .find(|ancestor| {
            ancestor
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "lsp-packages" || name == "lsp-binaries")
        })
        .unwrap_or(folder)
        .to_path_buf()
}
