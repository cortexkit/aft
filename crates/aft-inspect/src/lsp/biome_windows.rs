//! Resolve a Windows npm shim to the proxy it would start through Node.

use std::path::{Path, PathBuf};

const NPM_ENTRY: &str = "@biomejs/biome/bin/biome";

pub(super) fn resolve_native_proxy(
    shim: &Path,
    arch: &str,
    binary_override: Option<&Path>,
) -> Option<PathBuf> {
    let shim_dir = shim.parent()?;
    // Both local (.bin) and npm global shims reference the package's JS entry.
    // Leave custom batch files alone, even if they sit next to node_modules.
    let script = crate::bounded_io::read_content_to_string(shim)
        .ok()?
        .replace('\\', "/");
    if !script.contains(NPM_ENTRY) {
        return None;
    }
    let modules = if shim_dir.ends_with("node_modules/.bin") {
        shim_dir.parent()?.to_path_buf()
    } else {
        shim_dir.join("node_modules")
    };
    // Node resolves from the real JS file, not the shim directory. This also
    // finds pnpm's version-specific dependency before any hoisted package.
    let launcher = modules.join(NPM_ENTRY).canonicalize().ok()?;
    let launcher_dir = launcher.parent()?;
    if let Some(binary) = binary_override.filter(|path| !path.as_os_str().is_empty()) {
        // The JS entry uses require.resolve(BIOME_BINARY) first. If we cannot
        // resolve the override to an executable, let the original shim try it.
        if !binary
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return None;
        }
        return if binary.is_absolute() || binary.starts_with(".") || binary.starts_with("..") {
            existing_file(launcher_dir.join(binary))
        } else {
            resolve_package_file(launcher_dir, binary)
        };
    }
    // Mirrors the win32 entries in @biomejs/biome/bin/biome.
    let platform_package = match arch {
        "x86_64" => "@biomejs/cli-win32-x64/biome.exe",
        "aarch64" => "@biomejs/cli-win32-arm64/biome.exe",
        _ => return None,
    };
    resolve_package_file(launcher_dir, Path::new(platform_package))
}

fn resolve_package_file(launcher_dir: &Path, file: &Path) -> Option<PathBuf> {
    launcher_dir
        .ancestors()
        .filter(|dir| !dir.ends_with("node_modules"))
        .find_map(|dir| existing_file(dir.join("node_modules").join(file)))
}

fn existing_file(path: PathBuf) -> Option<PathBuf> {
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn npm_shim(root: &Path) -> PathBuf {
        let modules = root.join("node_modules");
        let shim = modules.join(".bin/biome.cmd");
        // The script must not run when its native dependency is available.
        write_file(
            &shim,
            "@rem ..\\@biomejs\\biome\\bin\\biome\r\n@exit /b 0\r\n",
        );
        write_file(&modules.join(NPM_ENTRY), "// fixture JS entry");
        shim
    }

    #[test]
    fn resolves_windows_biome_package_for_each_supported_architecture() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let shim = npm_shim(&root);
        let modules = root.join("node_modules");
        let x64 = modules.join("@biomejs/cli-win32-x64/biome.exe");
        let arm64 = modules.join("@biomejs/cli-win32-arm64/biome.exe");
        write_file(&x64, "x64");
        write_file(&arm64, "arm64");

        assert_eq!(resolve_native_proxy(&shim, "x86_64", None), Some(x64));
        assert_eq!(resolve_native_proxy(&shim, "aarch64", None), Some(arm64));
        assert_eq!(resolve_native_proxy(&shim, "x86", None), None);
    }

    #[test]
    fn resolves_from_the_selected_biome_package_before_the_hoist() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let shim = npm_shim(&root);
        let cli = "@biomejs/cli-win32-x64/biome.exe";
        let hoisted = root.join("node_modules").join(cli);
        let nested = root
            .join("node_modules/@biomejs/biome/node_modules")
            .join(cli);
        write_file(&hoisted, "hoisted");
        write_file(&nested, "nested");

        assert_eq!(resolve_native_proxy(&shim, "x86_64", None), Some(nested));
        assert_eq!(
            resolve_native_proxy(&shim, "x86_64", Some(&hoisted)),
            Some(hoisted)
        );
        assert_eq!(
            resolve_native_proxy(&shim, "x86_64", Some(&root.join("missing.exe"))),
            None
        );
        write_file(&shim, "@echo not an npm shim");
        assert_eq!(resolve_native_proxy(&shim, "x86_64", None), None);
    }

    #[cfg(windows)]
    fn spawn_proxy(
        root: &Path,
        shim: &Path,
        registry: super::super::child_registry::LspChildRegistry,
    ) -> super::super::client::LspClient {
        use super::super::{
            client::LspClient,
            registry::{ServerKind, TeardownMode},
        };

        let (events, _) = crossbeam_channel::unbounded();
        let mut client = LspClient::spawn(
            ServerKind::Biome,
            root.to_path_buf(),
            shim,
            &["lsp-proxy".into()],
            &[("BIOME_BINARY".into(), String::new())].into(),
            events,
            registry,
        )
        .unwrap();
        client.teardown = TeardownMode::DisconnectOnly;
        client
    }

    #[cfg(windows)]
    #[test]
    fn biome_launcher_exit_is_not_a_proxy_reap() {
        use super::super::{
            child_registry::LspChildRegistry, manager::LspManager, registry::ServerKind,
            roots::ServerKey, LspError,
        };
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let shim = npm_shim(temp.path());
        let registry = LspChildRegistry::new();
        let mut client = spawn_proxy(temp.path(), &shim, registry.clone());
        let launcher = client.wait_for_exit(Duration::from_secs(5)).unwrap();
        assert!(launcher.success());
        let error = client.shutdown().unwrap_err();
        assert!(matches!(error, LspError::ProxyNotReaped(_)));
        assert!(error.to_string().contains("only the launcher"));

        let key = ServerKey {
            kind: ServerKind::Biome,
            root: temp.path().to_path_buf(),
        };
        let client = spawn_proxy(temp.path(), &shim, registry.clone());
        let report = LspManager::shutdown_taken_clients(vec![(key, client)], registry);
        assert_eq!(report.graceful, 0, "{report:?}");
        assert_eq!(report.unreaped, 1, "{report:?}");
    }

    #[cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn kill_all_signals_the_native_biome_child() {
        use super::super::child_registry::LspChildRegistry;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let shim = npm_shim(temp.path());
        let cli = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        let native = temp
            .path()
            .join(format!("node_modules/@biomejs/cli-win32-{cli}/biome.exe"));
        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        std::fs::copy(crate::fake_lsp_test_helper::fake_server_binary(), native).unwrap();

        let registry = LspChildRegistry::new();
        let mut client = spawn_proxy(temp.path(), &shim, registry.clone());
        let report = client.exit_report(client.phase(), None, false);
        assert!(report.command.contains(&format!("cli-win32-{cli}")));
        assert_eq!(registry.kill_all(), 1);
        let status = client.wait_for_exit(Duration::from_secs(5)).unwrap();
        assert!(
            !status.success(),
            "the fallback batch script exited instead"
        );
    }
}
