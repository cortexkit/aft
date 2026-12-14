use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aft_lsp_install::cache_paths::CachePaths;
use aft_lsp_install::npm_run::{NpmInstallOptions, NpmInstaller};
use aft_lsp_install::npm_select::NpmCandidate;
use aft_lsp_install::tables::{Arch, Host, Platform};
use aft_lsp_install::validate::CacheValidator;
use aft_lsp_install::version::VersionCheck;
use chrono::{DateTime, Utc};

pub const HOST: Host = Host {
    platform: Platform::Linux,
    arch: Arch::X64,
};
pub const PKG: &str = "typescript-language-server";
pub const PAYLOAD: &[u8] = b"fixture language server\n";

pub fn now() -> DateTime<Utc> {
    "2026-03-15T00:00:00Z".parse().unwrap()
}

pub fn options(pin: Option<&str>) -> NpmInstallOptions<'_> {
    NpmInstallOptions {
        host: HOST,
        pin,
        grace_days: 7,
        now: &now,
        write_version_check: &write_check,
    }
}

fn write_check(path: &Path, check: &VersionCheck) -> io::Result<()> {
    check.write(path)
}

pub fn validator(root: &Path) -> CacheValidator {
    CacheValidator::new(CachePaths::new(root.join("cache")))
}

pub fn offline(candidates: Vec<NpmCandidate>) -> NpmInstaller {
    aft_base::platform_tls::install_default_provider();
    NpmInstaller::new(
        aft_lsp_install::http::client_builder()
            .no_proxy()
            .build()
            .unwrap(),
        "https://npm-fixture.invalid".parse().unwrap(),
        candidates,
    )
    .unwrap()
}

pub fn real_layout(root: &Path, manifest_version: &str, body: &str) -> NpmCandidate {
    let cli = write_manifest(root, manifest_version);
    executable(&cli, body);
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let command = bin_dir.join("npm");
    std::os::unix::fs::symlink(cli, &command).unwrap();
    NpmCandidate { command, bin_dir }
}

pub fn shim_layout(root: &Path, node_body: &str) -> NpmCandidate {
    let cli = write_manifest(root, "10.1.0");
    fs::write(cli, "// npm CLI fixture\n").unwrap();
    executable(&root.join("node.exe"), node_body);
    let command = root.join("npm.cmd");
    executable(&command, "exit 91");
    NpmCandidate {
        command,
        bin_dir: root.to_owned(),
    }
}

fn write_manifest(root: &Path, version: &str) -> PathBuf {
    let npm = root.join("node_modules/npm");
    let cli = npm.join("bin/npm-cli.js");
    fs::create_dir_all(cli.parent().unwrap()).unwrap();
    fs::write(
        npm.join("package.json"),
        format!(r#"{{"name":"npm","version":"{version}","bin":{{"npm":"bin/npm-cli.js"}}}}"#),
    )
    .unwrap();
    cli
}

pub fn executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

pub const INSTALL_BODY: &str = r#"
test "$1" = install
test "$2" = --no-save
test "$3" = --ignore-scripts
test "$4" = --silent
test -f .aft-installing
grep -q '"name":"aft-lsp-cache"' package.json
printf '%s\n' "$*" >> install.log
if test -f gate; then
    while ! test -f release; do sleep 0.02; done
fi
mkdir -p node_modules/.bin
printf 'fixture language server\n' > node_modules/.bin/typescript-language-server
"#;

pub async fn await_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fixture did not create {}", path.display()));
}
