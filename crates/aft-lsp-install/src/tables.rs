use std::path::PathBuf;

use aft_base::managed_lsp as managed;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl Platform {
    pub fn executable_name(self, binary: &str) -> String {
        match self {
            Self::Windows => format!("{binary}.exe"),
            _ => binary.to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arch {
    X64,
    Arm64,
}

impl Arch {
    fn rust_name(self) -> &'static str {
        match self {
            Self::X64 => "x86_64",
            Self::Arm64 => "aarch64",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Host {
    pub platform: Platform,
    pub arch: Arch,
}

impl Host {
    pub fn detect() -> Option<Self> {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub fn from_os_arch(os: &str, arch: &str) -> Option<Self> {
        Some(Self {
            platform: match os {
                "linux" => Platform::Linux,
                "macos" => Platform::Macos,
                "windows" => Platform::Windows,
                _ => return None,
            },
            arch: match arch {
                "x86_64" => Arch::X64,
                "aarch64" => Arch::Arm64,
                _ => return None,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveType {
    TarGz,
    TarXz,
    Zip,
}

impl ArchiveType {
    fn suffix(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::TarXz => "tar.xz",
            Self::Zip => "zip",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct AssetRule {
    pub name: String,
    pub archive: ArchiveType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    Distribution,
    Standalone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeKind {
    File,
    Directory,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RuntimePath {
    pub path: PathBuf,
    pub kind: RuntimeKind,
}

#[derive(Clone, Copy, Debug)]
pub struct NpmSpec {
    pub package: &'static str,
    pub supported_major: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct GithubSpec {
    pub repo: &'static str,
    pub layout: Layout,
    pub smoke_args: &'static [&'static str],
    asset: GithubRule,
}

#[derive(Clone, Copy, Debug)]
enum GithubRule {
    Clangd,
    LuaLs,
    Zls,
    Tinymist,
    Texlab,
}

impl GithubSpec {
    pub fn supports(self, host: Option<Host>) -> bool {
        host.is_some_and(|host| {
            !matches!(self.asset, GithubRule::Clangd)
                || host.platform != Platform::Linux
                || host.arch != Arch::Arm64
        })
    }

    /// `version` is the release tag after removing a leading `v`.
    pub fn asset(self, host: Host, version: &str) -> Option<AssetRule> {
        if !self.supports(Some(host)) {
            return None;
        }
        let platform = host.platform;
        let arch = host.arch.rust_name();
        let windows = platform == Platform::Windows;
        let zip_on_windows = |unix| if windows { ArchiveType::Zip } else { unix };
        let os = match platform {
            Platform::Linux => "linux",
            Platform::Macos => "macos",
            Platform::Windows => "windows",
        };
        let (stem, archive) = match self.asset {
            GithubRule::Clangd => {
                let os = if platform == Platform::Macos {
                    "mac"
                } else {
                    os
                };
                (format!("clangd-{os}-{version}"), ArchiveType::Zip)
            }
            GithubRule::LuaLs => {
                let os = match platform {
                    Platform::Linux => "linux",
                    Platform::Macos => "darwin",
                    Platform::Windows => "win32",
                };
                let arch = match host.arch {
                    Arch::X64 => "x64",
                    Arch::Arm64 => "arm64",
                };
                (
                    format!("lua-language-server-{version}-{os}-{arch}"),
                    zip_on_windows(ArchiveType::TarGz),
                )
            }
            GithubRule::Zls => (
                format!("zls-{arch}-{os}"),
                zip_on_windows(ArchiveType::TarXz),
            ),
            GithubRule::Tinymist => {
                let triple = match platform {
                    Platform::Linux => "unknown-linux-gnu",
                    Platform::Macos => "apple-darwin",
                    Platform::Windows => "pc-windows-msvc",
                };
                (
                    format!("tinymist-{arch}-{triple}"),
                    zip_on_windows(ArchiveType::TarGz),
                )
            }
            GithubRule::Texlab => (
                format!("texlab-{arch}-{os}"),
                zip_on_windows(ArchiveType::TarGz),
            ),
        };
        Some(AssetRule {
            name: format!("{stem}.{}", archive.suffix()),
            archive,
        })
    }

    /// Where the program is after unpacking. If an archive has one more folder
    /// around everything, the installer removes that folder, so it isn't
    /// listed here. `version` is the release tag after removing a leading `v`.
    pub fn binary_in_archive(self, platform: Platform, binary: &str, version: &str) -> PathBuf {
        let executable = platform.executable_name(binary);
        match self.asset {
            GithubRule::Clangd => PathBuf::from(format!("clangd_{version}"))
                .join("bin")
                .join(executable),
            GithubRule::LuaLs => PathBuf::from("bin").join(executable),
            _ => PathBuf::from(executable),
        }
    }

    /// `version` is the release tag after removing a leading `v`.
    pub fn required_runtime_paths(self, version: &str) -> Vec<RuntimePath> {
        match self.asset {
            // clangd finds its bundled builtin headers relative to its executable.
            GithubRule::Clangd => vec![RuntimePath {
                path: PathBuf::from(format!("clangd_{version}"))
                    .join("lib")
                    .join("clang"),
                kind: RuntimeKind::Directory,
            }],
            GithubRule::LuaLs => vec![
                RuntimePath {
                    path: "main.lua".into(),
                    kind: RuntimeKind::File,
                },
                RuntimePath {
                    path: "script".into(),
                    kind: RuntimeKind::Directory,
                },
            ],
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum InstallSource {
    Npm(NpmSpec),
    Github(GithubSpec),
}

#[derive(Debug)]
pub struct ServerSpec {
    pub id: &'static str,
    pub binary: &'static str,
    pub extensions: &'static [&'static str],
    pub root_markers: &'static [&'static str],
    pub package_json_deps: &'static [&'static str],
    pub source: InstallSource,
}

impl ServerSpec {
    pub fn supports(&self, host: Option<Host>) -> bool {
        match self.source {
            InstallSource::Npm(_) => true,
            InstallSource::Github(spec) => spec.supports(host),
        }
    }

    pub fn pin_key(&self) -> &'static str {
        match self.source {
            InstallSource::Npm(spec) => spec.package,
            InstallSource::Github(spec) => spec.repo,
        }
    }
}

macro_rules! npm {
    ($id:expr, $package:literal, $bin:literal, $exts:expr, $markers:expr, $deps:expr, $major:expr) => {
        ServerSpec {
            id: $id,
            binary: $bin,
            extensions: $exts,
            root_markers: $markers,
            package_json_deps: $deps,
            source: InstallSource::Npm(NpmSpec {
                package: $package,
                supported_major: $major,
            }),
        }
    };
}

macro_rules! github {
    ($id:expr, $repo:literal, $bin:literal, $exts:expr, $markers:expr, $layout:ident, $rule:ident) => {
        ServerSpec {
            id: $id,
            binary: $bin,
            extensions: $exts,
            root_markers: $markers,
            package_json_deps: &[],
            source: InstallSource::Github(GithubSpec {
                repo: $repo,
                layout: Layout::$layout,
                smoke_args: &["--version"],
                asset: GithubRule::$rule,
            }),
        }
    };
}

const JS_MARKERS: &[&str] = &["tsconfig.json", "jsconfig.json", "package.json"];

/// Discovery order: npm, then GitHub. Publication moves the SDK to the front
/// so the SDK lookup doesn't find a server package's private copy first.
pub static SERVERS: &[ServerSpec] = &[
    npm!(
        managed::TYPESCRIPT.id,
        "typescript-language-server",
        "typescript-language-server",
        managed::TYPESCRIPT.extensions,
        JS_MARKERS,
        &[],
        None
    ),
    // The fallback supplies lib/tsserver.js, which TypeScript 7 no longer ships.
    npm!(
        managed::TYPESCRIPT_SDK_ID,
        "typescript",
        "tsserver",
        managed::TYPESCRIPT.extensions,
        JS_MARKERS,
        &[],
        Some(5)
    ),
    npm!(
        managed::PYTHON.id,
        "pyright",
        "pyright-langserver",
        managed::PYTHON.extensions,
        &["pyproject.toml", "pyrightconfig.json", "requirements.txt"],
        &[],
        None
    ),
    npm!(
        managed::YAML.id,
        "yaml-language-server",
        "yaml-language-server",
        managed::YAML.extensions,
        &[],
        &[],
        None
    ),
    npm!(
        managed::BASH.id,
        "bash-language-server",
        "bash-language-server",
        managed::BASH.extensions,
        &[],
        &[],
        None
    ),
    npm!(
        managed::DOCKERFILE.id,
        "dockerfile-language-server-nodejs",
        "docker-langserver",
        managed::DOCKERFILE.extensions,
        &["Dockerfile", "dockerfile"],
        &[],
        None
    ),
    npm!(
        managed::VUE.id,
        "@vue/language-server",
        "vue-language-server",
        managed::VUE.extensions,
        &[
            "vue.config.js",
            "vue.config.mjs",
            "vue.config.ts",
            "nuxt.config.js",
            "nuxt.config.mjs",
            "nuxt.config.ts",
            "nuxt.config.cjs"
        ],
        &["vue", "@vue/runtime-core", "nuxt"],
        None
    ),
    npm!(
        managed::ASTRO.id,
        "@astrojs/language-server",
        "astro-ls",
        managed::ASTRO.extensions,
        &[
            "astro.config.js",
            "astro.config.mjs",
            "astro.config.ts",
            "astro.config.cjs"
        ],
        &["astro"],
        None
    ),
    npm!(
        managed::SVELTE.id,
        "svelte-language-server",
        "svelteserver",
        managed::SVELTE.extensions,
        &[
            "svelte.config.js",
            "svelte.config.mjs",
            "svelte.config.ts",
            "svelte.config.cjs"
        ],
        &["svelte", "@sveltejs/kit"],
        None
    ),
    npm!(
        managed::PHP.id,
        "intelephense",
        "intelephense",
        managed::PHP.extensions,
        &[],
        &[],
        None
    ),
    npm!(
        managed::BIOME.id,
        "@biomejs/biome",
        "biome",
        managed::BIOME.extensions,
        &["biome.json", "biome.jsonc"],
        &[],
        None
    ),
    github!(
        managed::CLANGD.id,
        "clangd/clangd",
        "clangd",
        managed::CLANGD.extensions,
        &["compile_commands.json", "compile_flags.txt", ".clangd"],
        Distribution,
        Clangd
    ),
    github!(
        managed::LUA.id,
        "LuaLS/lua-language-server",
        "lua-language-server",
        managed::LUA.extensions,
        &[".luarc.json", ".luarc.jsonc", ".stylua.toml", "stylua.toml"],
        Distribution,
        LuaLs
    ),
    github!(
        managed::ZLS.id,
        "zigtools/zls",
        "zls",
        managed::ZLS.extensions,
        &["build.zig"],
        Standalone,
        Zls
    ),
    github!(
        managed::TINYMIST.id,
        "Myriad-Dreamin/tinymist",
        "tinymist",
        managed::TINYMIST.extensions,
        &["typst.toml"],
        Standalone,
        Tinymist
    ),
    github!(
        managed::TEXLAB.id,
        "latex-lsp/texlab",
        "texlab",
        managed::TEXLAB.extensions,
        &[".latexmkrc", "latexmkrc", ".texlabroot", "texlabroot"],
        Standalone,
        Texlab
    ),
];

pub fn server(id: &str) -> Option<&'static ServerSpec> {
    SERVERS.iter().find(|spec| spec.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github(id: &str) -> GithubSpec {
        match server(id).unwrap().source {
            InstallSource::Github(spec) => spec,
            _ => panic!("expected a GitHub server"),
        }
    }

    #[test]
    fn github_asset_rules_cover_supported_hosts() {
        use ArchiveType::*;
        // The last column is the program's path as the published archive lists it.
        let fixtures = [
            (
                "clangd",
                "macos",
                "aarch64",
                "clangd-mac-21.1.0.zip",
                Zip,
                "clangd_21.1.0/bin/clangd",
            ),
            (
                "clangd",
                "linux",
                "x86_64",
                "clangd-linux-21.1.0.zip",
                Zip,
                "clangd_21.1.0/bin/clangd",
            ),
            (
                "clangd",
                "windows",
                "x86_64",
                "clangd-windows-21.1.0.zip",
                Zip,
                "clangd_21.1.0/bin/clangd.exe",
            ),
            (
                "lua-ls",
                "macos",
                "aarch64",
                "lua-language-server-21.1.0-darwin-arm64.tar.gz",
                TarGz,
                "bin/lua-language-server",
            ),
            (
                "lua-ls",
                "windows",
                "x86_64",
                "lua-language-server-21.1.0-win32-x64.zip",
                Zip,
                "bin/lua-language-server.exe",
            ),
            (
                "zls",
                "linux",
                "aarch64",
                "zls-aarch64-linux.tar.xz",
                TarXz,
                "zls",
            ),
            (
                "zls",
                "windows",
                "x86_64",
                "zls-x86_64-windows.zip",
                Zip,
                "zls.exe",
            ),
            (
                "tinymist",
                "windows",
                "aarch64",
                "tinymist-aarch64-pc-windows-msvc.zip",
                Zip,
                "tinymist.exe",
            ),
            (
                "tinymist",
                "linux",
                "x86_64",
                "tinymist-x86_64-unknown-linux-gnu.tar.gz",
                TarGz,
                "tinymist-x86_64-unknown-linux-gnu/tinymist",
            ),
            (
                "tinymist",
                "macos",
                "aarch64",
                "tinymist-aarch64-apple-darwin.tar.gz",
                TarGz,
                "tinymist-aarch64-apple-darwin/tinymist",
            ),
            (
                "texlab",
                "macos",
                "aarch64",
                "texlab-aarch64-macos.tar.gz",
                TarGz,
                "texlab",
            ),
            (
                "texlab",
                "windows",
                "x86_64",
                "texlab-x86_64-windows.zip",
                Zip,
                "texlab.exe",
            ),
        ];
        for (id, os, arch, name, archive, member) in fixtures {
            let host = Host::from_os_arch(os, arch).unwrap();
            assert_eq!(
                github(id).asset(host, "21.1.0"),
                Some(AssetRule {
                    name: name.into(),
                    archive
                })
            );
            let temp = tempfile::tempdir().unwrap();
            let extracted = temp.path().join("extracted");
            let listed = extracted.join(member);
            std::fs::create_dir_all(listed.parent().unwrap()).unwrap();
            std::fs::write(&listed, member).unwrap();
            let program =
                github(id).binary_in_archive(host.platform, server(id).unwrap().binary, "21.1.0");
            crate::extract::unwrap_single_folder(&extracted, &program).unwrap();
            assert_eq!(
                std::fs::read_to_string(extracted.join(&program))
                    .ok()
                    .as_deref(),
                Some(member),
                "{name}"
            );
        }
        let arm_linux = Host::from_os_arch("linux", "aarch64").unwrap();
        assert_eq!(github("clangd").asset(arm_linux, "21.1.0"), None);
        assert!(Host::from_os_arch("freebsd", "x86_64").is_none());
        assert!(Host::from_os_arch("linux", "x86").is_none());
    }
}
