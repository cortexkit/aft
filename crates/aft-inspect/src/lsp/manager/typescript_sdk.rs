use std::path::{Path, PathBuf};

use super::merge_json_override;
use crate::config::Config;
use crate::lsp::typescript_project::{
    find_project_typescript_package, unservable_typescript_reason,
};
use crate::lsp::LspError;

pub(super) fn typescript_runtime_options(
    configured: Option<serde_json::Value>,
    source_file: &Path,
    server_root: &Path,
    config: &Config,
    folders: &[PathBuf],
    excluded: Option<&Path>,
) -> Result<(serde_json::Value, String), LspError> {
    let mut options = configured.unwrap_or_else(|| serde_json::json!({}));
    if options
        .pointer("/tsserver/path")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|p| !p.is_empty())
    {
        return Ok((
            options,
            "TypeScript: explicit tsserver.path override (version managed by configuration)".into(),
        ));
    }
    let boundary = config
        .project_root
        .as_deref()
        .filter(|p| source_file.starts_with(p))
        .unwrap_or(server_root);
    let project = find_project_typescript_package(source_file, boundary);
    // A worker must not bring the compiler either, where no sandbox holds it.
    let project_excluded = project.as_ref().filter(|project| {
        excluded.is_some_and(|folder| {
            crate::lsp::server_start::lies_in(&project.package_dir.join("package.json"), folder)
        })
    });
    let (lib, fallback) = match project
        .as_ref()
        .filter(|_| project_excluded.is_none())
        .cloned()
    {
        // The built-in server is swapped for the native language server before
        // this point, but an install can change between selection and spawn.
        // A TypeScript 7+ project must still not be served by the cached 5.x
        // SDK: its diagnostics would silently follow another compiler's
        // defaults and accept options TypeScript 7 removed. Leave SDK discovery
        // to the selected server.
        Some(project) if project.is_native_compiler() => {
            return Ok((
                options,
                format!(
                    "TypeScript {}: native compiler at {}, which has no tsserver; AFT cache fallback not used",
                    project.version,
                    project.package_dir.display()
                ),
            ));
        }
        // An unreadable version, or TypeScript 6 or earlier without
        // tsserver.js: typescript-language-server would fail in initialize,
        // and serving the project with the cached SDK would report another
        // compiler's results. Name the installation instead of spawning.
        Some(project) => {
            let sdk = project
                .major()
                .and_then(|_| project.resolved_tsserver())
                .ok_or_else(|| LspError::ServerNotReady(unservable_typescript_reason(&project)))?;
            (sdk.package_dir.join("lib"), false)
        }
        None => {
            let Some(lib) = folders
                .iter()
                .filter_map(|bin| bin.parent())
                .map(|modules| modules.join("typescript").join("lib"))
                .find(|lib| aft_base::network_share::look::is_file(&lib.join("tsserver.js")))
            else {
                if let Some(project) = project_excluded {
                    return Err(LspError::ServerNotReady(
                        crate::lsp::server_start::program_in_checkout_reason(
                            "TypeScript",
                            &project.package_dir,
                        ),
                    ));
                }
                // typescript-language-server can still find a global or
                // bundled SDK that AFT does not resolve, so let it try.
                return Ok((
                    options,
                    "TypeScript: server-managed SDK resolution (version not reported by AFT)"
                        .into(),
                ));
            };
            (lib, true)
        }
    };
    let version = crate::bounded_io::read_config(&lib.parent().unwrap().join("package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|json| {
            json.get("version")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".into());
    let path = lib.join("tsserver.js");
    merge_json_override(
        &mut options,
        serde_json::json!({"tsserver": {"path": path}}),
    );
    let source = if fallback {
        "AFT cache fallback; not the project's pinned TypeScript"
    } else {
        "project installation"
    };
    Ok((
        options,
        format!("TypeScript {version}: {source} ({})", path.display()),
    ))
}
