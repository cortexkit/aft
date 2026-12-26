//! Ids and direct file extensions shared by LSP discovery and dispatch.
//! Workspace roots, discovery-only hints and protocol language IDs are separate.

pub struct ManagedServer {
    pub id: &'static str,
    pub extensions: &'static [&'static str],
}

macro_rules! server {
    ($name:ident, $id:literal, [$($ext:literal),+]) => {
        pub const $name: ManagedServer = ManagedServer { id: $id, extensions: &[$($ext),+] };
    };
}

server!(
    TYPESCRIPT,
    "typescript",
    ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"]
);
pub const TYPESCRIPT_SDK_ID: &str = "typescript-sdk";
server!(PYTHON, "python", ["py", "pyi"]);
server!(YAML, "yaml", ["yaml", "yml"]);
server!(BASH, "bash", ["sh", "bash", "zsh"]);
server!(DOCKERFILE, "dockerfile", ["dockerfile"]);
server!(VUE, "vue", ["vue"]);
server!(ASTRO, "astro", ["astro"]);
server!(SVELTE, "svelte", ["svelte"]);
server!(PHP, "php-intelephense", ["php"]);
server!(
    BIOME,
    "biome",
    ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "json", "jsonc"]
);
server!(
    CLANGD,
    "clangd",
    ["c", "cpp", "cc", "cxx", "c++", "h", "hpp", "hh", "hxx", "h++"]
);
server!(LUA, "lua-ls", ["lua"]);
server!(ZLS, "zls", ["zig", "zon"]);
server!(TINYMIST, "tinymist", ["typ", "typc"]);
server!(TEXLAB, "texlab", ["tex", "bib"]);
