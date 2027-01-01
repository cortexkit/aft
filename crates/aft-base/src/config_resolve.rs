//! Pure aft.jsonc tier resolver.
//!
//! This module mirrors the TypeScript config pipeline for the core-consumed
//! slice: raw JSONC tiers -> strict raw schema -> user/project trust merge ->
//! flat [`Config`]. It intentionally performs no IO; callers supply the already
//! read config documents.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::de;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use crate::config::{
    expand_index_root_path, normalize_git_co_author, ApiKeyReference, BackupConfig, Config,
    DocumentMeaning, GhShimConfig, GitConfig, GithubConfig, IdleConfig, IndexConfig, IndexKind,
    IndexRootConfig, IndexesConfig, InspectCategories, InspectConfig, OutsideProject,
    ProjectFilters, RemoteExecConfig, RerankBackendKind, RerankConfig, SandboxConfig,
    SandboxProgramPolicy, SearchConfig, SemanticBackend, SemanticBackendConfig, UserServerDef,
    VaultApiKey, DEFAULT_BASH_WATCH_SYNC_MAX_MS, DEFAULT_BASH_WORKER_WAIT_MAX_MS,
    DEFAULT_IDLE_ROOT_TTL_MINUTES, DEFAULT_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
    MAX_BASH_WATCH_SYNC_MAX_MS, MAX_IDLE_ROOT_TTL_MINUTES, MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
    MAX_SEMANTIC_QUERY_TIMEOUT_MS, MIN_BASH_WATCH_SYNC_MAX_MS, MIN_BASH_WORKER_WAIT_MAX_MS,
    MIN_IDLE_ROOT_TTL_MINUTES, MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS, MIN_SEMANTIC_QUERY_TIMEOUT_MS,
};
use crate::feature_config;
use crate::harness::Harness;
use crate::jsonc::strip_jsonc;

mod local_history;
mod parsed;
pub mod personal_settings;
mod provider_env;
mod sandbox_programs;
pub mod schema;
pub use local_history::{read_local_history_switch, LocalHistorySwitch, SwitchValue};
pub(crate) use parsed::ParsedConfigDocument;
pub use sandbox_programs::{privileged_program_inside, SANDBOX_PROGRAM_NAME};

const FOREGROUND_WAIT_WINDOW_DEFAULT_MS: u64 = 15_000;
const FOREGROUND_WAIT_WINDOW_MIN_MS: u64 = 5_000;

// Semantic budget clamps — restored from the deleted configure-time
// parse_semantic_config so the tier-resolved Config matches the historical
// clamping (zero-behavior-change relocation, not a new policy).
const MAX_SEMANTIC_TIMEOUT_MS: u64 = 120_000;
const MAX_SEMANTIC_BATCH_SIZE: usize = 1_024;

const USER_ONLY_REASON: &str =
    "security: this setting only honors user-level config and project values are ignored";
const TOP_LEVEL_ONLY_REASON: &str =
    "This setting must be at the top level of the user settings file.";
const SEMANTIC_SECRET_REASON: &str =
    "security: semantic backend credentials and endpoints must come from user-level config";
const PROTECTED_TOOL_REASON: &str =
    "security: a project config cannot disable aft_safety or a host tool slot (read, write, edit, apply_patch, grep, glob, bash)";
const LSP_USER_ONLY_REASON: &str =
    "security: LSP executable-origin and diagnostic-suppression settings must come from user-level config";
const REMOTE_EXEC_PROJECT_REASON: &str =
    "security: a project config may only turn remote_exec off; enabling remote runs and choosing their runner must come from user-level config";
const RERANK_PROJECT_REASON: &str =
    "security: a project config may only turn search.rerank off; every other rerank setting must come from user-level config";

/// One raw config document supplied by the host plugin.
///
/// `tier` is trusted process metadata stamped by the caller. The document body is
/// never allowed to relabel itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigTier {
    pub tier: String,
    pub source: String,
    pub doc: String,
}

/// A project-tier key that was intentionally ignored at the user/project trust boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedKey {
    pub key: String,
    pub tier: String,
    pub reason: String,
}

/// A non-fatal config issue reported back to the caller during configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWarning {
    pub code: &'static str,
    pub key: &'static str,
    pub tier: String,
    pub value: String,
    pub message: String,
}

/// Diagnostics produced while resetting an existing runtime config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveDiagnostics {
    pub dropped: Vec<DroppedKey>,
    pub warnings: Vec<ConfigWarning>,
    /// Rejection diagnostics. When non-empty the candidate was rejected as a
    /// whole and the base config was left untouched.
    pub errors: Vec<String>,
}

/// Fully resolved core config plus trust-boundary diagnostics.
#[derive(Debug, Clone)]
pub struct ResolveResult {
    pub config: Config,
    pub dropped: Vec<DroppedKey>,
    pub warnings: Vec<ConfigWarning>,
    /// Rejection diagnostics: a resolved configuration that is missing its
    /// registration list or an index switch (`invalid_resolved_config:...`).
    /// When non-empty `config` must not be used: the whole candidate load is
    /// rejected rather than continuing with defaults.
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RawDev {
    pub text_overrides: Option<BTreeMap<String, PathBuf>>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RawFileAccess {
    #[schemars(
        description = "Choose what AFT's file tools may do outside the project. With `ask_to_change`, a Fonso reads there without a question and asks you before it writes, moves or deletes something. In AFT 1.0, `ask_to_change` also lets your own OpenCode or Pi chat read outside the project through CortexKit, subject to your OpenCode permission rules. With `ask`, it asks before reading, too. Workers always ask. Saved logins stay closed in every case. The sandbox level is the limit for shell commands: with the sandbox off, a Fonso's commands can use every folder without asking."
    )]
    pub outside_project: Option<OutsideProject>,
}

/// Strict raw shape for aft.jsonc. This mirrors the TypeScript Zod schema, not
/// the flat runtime [`Config`]. Privileged process-state fields are deliberately
/// absent and therefore rejected by `deny_unknown_fields`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(description = "The settings of Agent Foundational Toolkit.")]
pub struct RawAftConfig {
    #[schemars(
        description = "Choose lean to use less memory with slower builds, or balanced; by default, AFT picks from this machine's RAM."
    )]
    pub memory: Option<crate::memory_profile::MemoryMode>,
    #[schemars(description = "Set how AFT makes sure its own files reach the disk.")]
    pub durability: Option<RawDurability>,
    #[schemars(skip)]
    pub dev: Option<RawDev>,
    #[schemars(description = "Set where AFT keeps its data on this machine.")]
    pub storage: Option<RawStorage>,
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    #[schemars(description = "Choose how agents read and edit files.")]
    pub edit_mode: Option<RawEditMode>,
    #[schemars(
        description = "Format each file with its language's formatter after an agent edits it; off by default."
    )]
    pub format_on_edit: Option<bool>,
    #[schemars(
        description = "Let agents read a file as it was at a past Git revision, such as a branch, tag or commit."
    )]
    pub revision_reads: Option<bool>,
    pub documents: Option<RawDocuments>,
    #[serde(deserialize_with = "deserialize_opt_timeout_secs")]
    #[schemars(range(min = 1, max = 600))]
    #[schemars(
        description = "Stop a formatter that runs longer than this many seconds and report formatting as skipped."
    )]
    pub formatter_timeout_secs: Option<u32>,
    #[serde(deserialize_with = "deserialize_opt_timeout_secs")]
    #[schemars(range(min = 1, max = 600))]
    #[schemars(
        description = "Stop a type checker that runs longer than this many seconds; the default is 30."
    )]
    pub type_checker_timeout_secs: Option<u32>,
    #[schemars(
        description = "Auto-validate after edits: 'syntax' (tree-sitter parse check) or 'full' (also runs type checker)."
    )]
    pub validate_on_edit: Option<RawValidateOnEdit>,
    #[schemars(description = "Choose a formatter for each language, instead of AFT's default.")]
    #[schemars(schema_with = "formatter_map_schema")]
    pub formatter: Option<HashMap<String, RawFormatter>>,
    #[schemars(description = "Choose a type checker for each language, instead of AFT's default.")]
    pub checker: Option<HashMap<String, RawChecker>>,
    #[schemars(
        description = "Choose how AFT tells you that a formatter, type checker or language server is missing."
    )]
    pub configure_warnings_delivery: Option<RawConfigureWarningsDelivery>,
    /// Raw presence is preserved: `None` (absent) and `Some([])` (explicit
    /// empty choice) mean different things until user-base resolution.
    #[schemars(
        description = "List the AFT tools to turn off; by default, the move and delete tools are off."
    )]
    pub disabled_tools: Option<Vec<String>>,
    #[schemars(description = "Settings for how AFT tools access files and folders.")]
    pub file_access: Option<RawFileAccess>,
    #[schemars(description = "Choose which search indexes AFT builds in the background.")]
    pub indexes: Option<RawIndexes>,
    #[schemars(
        description = "Keep search indexes for folders that you choose, even when no session is open in them."
    )]
    pub index: Option<RawIndex>,
    #[schemars(description = "Set up code health checks for the project.")]
    pub inspect: Option<RawInspect>,
    #[schemars(
        description = "Set how long AFT keeps index data for folders and checkouts that no session is using."
    )]
    pub idle: Option<RawIdle>,
    #[schemars(description = "Set how AFT keeps undo backups of the files that agents change.")]
    pub backup: Option<RawBackup>,
    #[schemars(description = "Choose what agents can do on GitHub.")]
    pub github: Option<RawGithub>,
    #[schemars(description = "Choose which program runs AFT's managed gh command.")]
    pub gh_shim: Option<RawGhShim>,
    #[schemars(description = "Choose how commits that agents make name a co-author.")]
    pub git: Option<RawGit>,
    #[schemars(description = "Settings that apply only to the Pi and OMP agent apps.")]
    pub pi: Option<RawPi>,
    #[schemars(
        description = "Choose how strictly AFT limits what agent shell commands can read and write."
    )]
    pub sandbox: Option<RawSandbox>,
    #[schemars(description = "Settings for AFT approval cards.")]
    pub approvals: Option<RawApprovals>,
    #[schemars(
        description = "Control how agents run shell commands and how AFT handles their output."
    )]
    pub bash: Option<RawBashFeatures>,
    #[schemars(description = "Set up the environment that shell commands start with.")]
    pub shell: Option<crate::config::ShellConfig>,
    #[schemars(
        description = "Turn on features that are still experimental and may change between releases."
    )]
    pub experimental: Option<RawExperimental>,
    #[schemars(description = "Set up the language servers that check code for errors.")]
    pub lsp: Option<RawLsp>,
    #[schemars(
        description = "Let agents fetch web pages from private network, loopback and link-local addresses."
    )]
    pub url_fetch_allow_private: Option<bool>,
    #[schemars(
        description = "Choose the service that powers meaning search, and how AFT connects to it."
    )]
    pub semantic: Option<RawSemantic>,
    #[schemars(description = "Settings for AFT's code search.")]
    pub search: Option<RawSearch>,
    #[schemars(
        description = "In OpenCode, update the AFT plugin automatically when a newer version is published."
    )]
    pub auto_update: Option<bool>,
    #[schemars(description = "Tune the connection between the agent plugin and AFT.")]
    pub bridge: Option<RawBridge>,
    #[schemars(description = "Choose how the agent plugin connects to AFT.")]
    pub subc: Option<RawSubc>,
    pub secrets: Option<RawSecrets>,

    #[schemars(description = "Run commands on a remote build server when an agent asks for it.")]
    pub remote_exec: Option<RawRemoteExec>,
    /// Set by the resolver, never read from a file: a project tier turned
    /// `remote_exec.enabled` off.
    #[serde(skip)]
    pub remote_exec_project_off: bool,
    /// Raw per-harness objects stay opaque until the resolver knows the active
    /// configure harness. Unknown harness names are intentionally ignored.
    #[schemars(description = "Override settings for one agent app only, such as OpenCode or Pi.")]
    pub harnesses: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RawDocuments {
    #[schemars(description = "Read text in scans and photos.")]
    pub scans: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RawDurability {
    #[schemars(
        description = "Make AFT's file writes survive a power loss, at some cost in speed, when this machine's operating system supports it."
    )]
    pub macos_full_sync: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RawSecrets {
    pub local: Option<RawLocalSecrets>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RawLocalSecrets {
    #[schemars(
        description = "Turns on approval-gated local secrets for sudo, ssh signing and git over HTTPS. Off by default. Only the base of the user config may set it; project files and harness blocks are ignored. A change takes effect after AFT restarts. On Linux a shell can still reach the user's own ssh agent socket directly, so the ssh approval there is a convenience, not a protection. A git command's own -c credential.helper=… option can bypass the credential helper list AFT clears in agent shells."
    )]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawEditMode {
    Default,
    Hashline,
    Unknown(String),
}

impl<'de> Deserialize<'de> for RawEditMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "default" => Self::Default,
            "hashline" => Self::Hashline,
            _ => Self::Unknown(value),
        })
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RawValidateOnEdit {
    Syntax,
    Full,
}

impl RawValidateOnEdit {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Syntax => "syntax",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RawFormatter {
    Biome,
    Oxfmt,
    Prettier,
    Deno,
    Ruff,
    Black,
    Rustfmt,
    Goimports,
    Gofmt,
    Nixfmt,
    None,
}

impl RawFormatter {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Biome => "biome",
            Self::Oxfmt => "oxfmt",
            Self::Prettier => "prettier",
            Self::Deno => "deno",
            Self::Ruff => "ruff",
            Self::Black => "black",
            Self::Rustfmt => "rustfmt",
            Self::Goimports => "goimports",
            Self::Gofmt => "gofmt",
            Self::Nixfmt => "nixfmt",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RawChecker {
    Tsc,
    Tsgo,
    Biome,
    Pyright,
    Ruff,
    Cargo,
    Go,
    Staticcheck,
    None,
}

impl RawChecker {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Tsc => "tsc",
            Self::Tsgo => "tsgo",
            Self::Biome => "biome",
            Self::Pyright => "pyright",
            Self::Ruff => "ruff",
            Self::Cargo => "cargo",
            Self::Go => "go",
            Self::Staticcheck => "staticcheck",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RawConfigureWarningsDelivery {
    Toast,
    Log,
    Chat,
}

/// Raw `indexes` block; each switch keeps its presence until resolution.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawIndexes {
    #[schemars(
        description = "Build a text index that makes grep, glob and search faster; when off, they scan the folder."
    )]
    pub trigram: Option<bool>,
    #[schemars(
        description = "Build an index that lets search find code by meaning; it can download a model and use CPU."
    )]
    pub semantic: Option<bool>,
    #[schemars(description = "Persisted call-graph store used by aft_callgraph and enrichment.")]
    pub callgraph: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawStorage {
    #[schemars(
        description = "Choose where AFT keeps its disk caches.",
        with = "RawCacheDir"
    )]
    pub cache_dir: Option<RawCacheDir>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RawCacheDir {
    Default {},
    MainDisk {},
    Dir { path: String },
}

#[derive(Debug, Clone, Deserialize, PartialEq, schemars::JsonSchema)]
// Nested objects mirror TS sub-schemas, which are non-strict z.object (unknown
// keys are silently stripped, the object survives). Only the TOP-LEVEL
// RawAftConfig is strict (matches AftConfigSchema.strict()). Privileged denylist
// fields are all top-level, so nested unknowns are harmlessly ignored.
pub struct RawSemantic {
    #[schemars(
        description = "Choose the embedding provider for meaning search; the default is Local AI Engine."
    )]
    pub backend: Option<SemanticBackend>,
    #[schemars(
        description = "Choose where to search documents by meaning. Notes already sent to your provider continue to use it until a document model is on this device."
    )]
    pub documents: Option<DocumentMeaning>,
    #[serde(default, deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(
        description = "Choose the embedding model; Local AI Engine uses its default model when none is set."
    )]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(
        description = "Set the base address of the embedding provider's server; OpenAI-compatible providers need one."
    )]
    pub base_url: Option<String>,
    #[schemars(
        description = "Name the CortexKit vault credential for the embedding provider using a {vault:<credential id>} reference. In standalone mode, use an {env:NAME} reference instead."
    )]
    pub api_key: Option<ApiKeyReference>,
    /// Background embedding request floor in milliseconds. HTTP batch deadlines
    /// scale above it using measured per-item latency.
    #[serde(default, deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Set the starting time limit, in milliseconds, for each embedding request; AFT raises it for large or slow batches."
    )]
    pub timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Wait up to this many milliseconds for the embedding of a search query."
    )]
    pub query_timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(
        description = "Choose the instruction that AFT sends to the embedding model with each search query."
    )]
    pub query_instruction: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_usize")]
    #[schemars(
        description = "Set the most items that AFT sends to the embedding provider in one batch."
    )]
    pub max_batch_size: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_usize")]
    #[schemars(
        description = "Set the most tokens a remote embedding provider gets per item; a change rebuilds the index."
    )]
    pub max_input_tokens: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_usize")]
    #[schemars(description = "Set the most project files that meaning search indexes.")]
    pub max_files: Option<usize>,
}

impl RawSemantic {
    fn is_empty(&self) -> bool {
        self.backend.is_none()
            && self.documents.is_none()
            && self.model.is_none()
            && self.base_url.is_none()
            && self.api_key.is_none()
            && self.timeout_ms.is_none()
            && self.query_timeout_ms.is_none()
            && self.query_instruction.is_none()
            && self.max_batch_size.is_none()
            && self.max_input_tokens.is_none()
            && self.max_files.is_none()
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawSearch {
    #[schemars(
        description = "Reorder the top search results with a ranking model; on with Local AI Engine by default."
    )]
    pub rerank: Option<RawRerank>,
}

/// Raw `search.rerank`. Parsing only: defaults and clamps belong to the search
/// engine, which owns every setting that can change result order.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawRerank {
    #[schemars(description = "Choose the reranking provider; the default is Local AI Engine.")]
    pub backend: Option<RerankBackendKind>,
    #[serde(deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(
        description = "Choose the reranking model; a remote server needs one, and Local AI Engine uses its default when none is set."
    )]
    pub model: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(description = "Set the base address of the remote reranking server.")]
    pub endpoint: Option<String>,
    #[schemars(
        description = "Name the CortexKit vault credential for the remote reranking server using a {vault:<credential id>} reference. In standalone mode, use an {env:NAME} reference instead."
    )]
    pub api_key: Option<ApiKeyReference>,
    #[serde(deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(description = "Set how many of the top search results get reordered.")]
    pub top_n: Option<u64>,
    #[serde(deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Keep the original result order when reranking takes longer than this many milliseconds."
    )]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
pub struct RawLsp {
    #[schemars(
        description = "Stop a language server after its repository goes this many minutes without AFT tool use."
    )]
    pub idle_minutes: Option<i64>,
    #[schemars(description = "Stop language servers that sit idle, to free memory.")]
    pub idle_shutdown: Option<bool>,
    #[schemars(
        description = "Set the most language servers that can run at once; AFT stops the least recently used one first."
    )]
    pub max_servers: Option<usize>,
    #[schemars(
        description = "Set the most rust-analyzer processes that subagent sessions can run at once."
    )]
    pub worker_rust_analyzers: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_opt_lsp_servers")]
    #[schemars(
        description = "User-defined LSP server map keyed by server id (e.g. { 'terraform-ls': { ... } })."
    )]
    pub servers: Option<BTreeMap<String, RawLspServerEntry>>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_trimmed_non_empty_string_vec"
    )]
    #[schemars(description = "List the built-in language servers that AFT must not start.")]
    pub disabled: Option<Vec<String>>,
    #[schemars(
        description = "Which Python LSP to use. 'auto' stays on Pyright while ty is experimental; select 'ty' explicitly to opt in without fallback."
    )]
    pub python: Option<RawPythonLsp>,
    #[schemars(
        description = "After each edit, wait for language servers to report errors in the file; off by default."
    )]
    pub diagnostics_on_edit: Option<bool>,
    #[schemars(
        description = "Install the language servers a project needs automatically; when off, you install them yourself."
    )]
    pub auto_install: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Install only language server versions that were released at least this many days ago."
    )]
    pub grace_days: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_versions_map")]
    #[schemars(description = "Pin language servers to exact versions.")]
    pub versions: Option<HashMap<String, String>>,
}

impl RawLsp {
    fn is_empty(&self) -> bool {
        self.idle_minutes.is_none()
            && self.idle_shutdown.is_none()
            && self.max_servers.is_none()
            && self.worker_rust_analyzers.is_none()
            && self.servers.is_none()
            && self.disabled.is_none()
            && self.python.is_none()
            && self.diagnostics_on_edit.is_none()
            && self.auto_install.is_none()
            && self.grace_days.is_none()
            && self.versions.is_none()
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RawPythonLsp {
    Pyright,
    Ty,
    Auto,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawLspServerEntry {
    #[serde(deserialize_with = "deserialize_opt_lsp_extensions")]
    #[schemars(
        description = "File extensions this server handles (e.g. ['.tf', '.tfvars']). Optional when overriding a built-in server — the built-in's extensions are inherited."
    )]
    pub extensions: Option<Vec<String>>,
    #[serde(deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(
        description = "LSP binary command (must be on PATH or absolute path). Optional when overriding a built-in server — the built-in's binary is inherited."
    )]
    pub binary: Option<String>,
    #[schemars(description = "Extra command-line arguments passed to the LSP binary.")]
    pub args: Option<Vec<String>>,
    #[serde(deserialize_with = "deserialize_opt_trimmed_non_empty_string_vec")]
    #[schemars(
        description = "Workspace root marker files. AFT walks up from each opened file looking for any of these."
    )]
    pub root_markers: Option<Vec<String>>,
    #[schemars(description = "Disable this server entirely without removing the config block.")]
    pub disabled: Option<bool>,
    #[schemars(
        description = "Extra environment variables passed to the LSP server child process."
    )]
    pub env: Option<HashMap<String, String>>,
    #[schemars(
        description = "JSON text passed as `initializationOptions` in the LSP `initialize` request. Invalid JSON prevents this server from starting."
    )]
    pub initialization_options: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawBashFeatures {
    #[schemars(
        description = "After each shell command, report the project files that the command changed."
    )]
    pub changed_files: Option<crate::config::BashChangedFiles>,
    /// Runtime gate for bash execution. Absent means on.
    #[schemars(
        description = "Let agents run shell commands; when off, AFT refuses every shell command."
    )]
    pub enabled: Option<bool>,
    #[schemars(
        description = "Rewrite common bash commands (cat, grep, find, sed, ls) into AFT tool calls for faster, formatted output."
    )]
    pub rewrite: Option<bool>,
    #[schemars(
        description = "Shorten the output of common build, test and Git commands so agents read less noise."
    )]
    pub compress: Option<bool>,
    #[schemars(
        description = "Choose whether to use `bash.filters` and filter files from every project, even without approval or prior trust. This setting has no effect when Bash output compression is off."
    )]
    pub project_filters: Option<ProjectFilters>,
    #[schemars(description = "Let agents run long shell commands in the background.")]
    pub background: Option<bool>,
    #[schemars(
        description = "When AFT's command service is down, run shell commands directly on this machine after you approve each one."
    )]
    pub host_fallback: Option<bool>,
    #[schemars(description = "Let subagents run shell commands in the background.")]
    pub subagent_background: Option<bool>,
    #[schemars(description = "Stop waiting on a long shell command when you send a new message.")]
    pub detach_on_user_message: Option<bool>,
    /// User-only and plugin-owned: Rust accepts and merges it, but never acts on it.
    #[schemars(
        description = "In OpenCode 2, check a shell command that AFT cannot read against your permission rules by its text instead of always asking you."
    )]
    pub match_unreadable_text: Option<bool>,
    #[schemars(
        description = "Add a database schema hint when a command fails on a missing SQLite table or column."
    )]
    pub db_schema_hints: Option<bool>,
    #[schemars(
        description = "Remind the agent from time to time that a background shell command is still running."
    )]
    pub long_running_reminder_enabled: Option<bool>,
    #[serde(deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Interval in milliseconds between mid-flight reminders for a still-running background bash task."
    )]
    pub long_running_reminder_interval_ms: Option<u64>,
    #[serde(deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Move a shell command to the background after it runs for this many milliseconds."
    )]
    pub foreground_wait_window_ms: Option<u64>,
    #[serde(deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Set the longest time, in milliseconds, that one wait on a background command can block the agent."
    )]
    pub watch_sync_max_ms: Option<u64>,
    #[serde(deserialize_with = "deserialize_opt_worker_wait_max_ms")]
    #[schemars(
        description = "Set the longest time, in milliseconds, that a subagent waits on one command before it gets control back."
    )]
    pub worker_wait_max_ms: Option<u64>,
    #[schemars(
        description = "Choose Give way to your apps if builds, tests and other commands of your Fonsos, or the indexing of a new project, slow your own apps down. Those then stay quick, but large builds and the first index take longer, on a Mac several times as long."
    )]
    pub priority: Option<crate::config::CommandPriority>,
    #[schemars(
        description = "On Linux, group each shell command's processes so AFT can limit and stop them together."
    )]
    pub linux_scope: Option<bool>,
    #[serde(deserialize_with = "deserialize_opt_linux_scope_max_runtime_secs")]
    #[schemars(range(min = 1, max = 4294967295_u64))]
    #[schemars(
        description = "On Linux, stop a shell command that runs longer than this many seconds unless it sets its own time limit."
    )]
    pub linux_scope_max_runtime_secs: Option<u64>,
    #[serde(deserialize_with = "deserialize_opt_memory_limit_mib")]
    #[schemars(range(min = 1, max = 4294967295_u64))]
    #[schemars(
        description = "Limit the memory, in MiB, that each local shell command can use; off by default."
    )]
    pub memory_limit_mib: Option<u64>,
    #[schemars(
        description = "On macOS, stop agent shell commands from using the privacy access that macOS gave the app; other systems ignore this setting."
    )]
    pub disclaim_privacy: Option<bool>,
    #[schemars(
        description = "In Pi, add the PowerShell tool when Pi does not report which of its tools are on."
    )]
    pub powershell_tool: Option<bool>,
    #[schemars(
        description = "Set environment variables for every local shell command that agents run."
    )]
    pub env: Option<BTreeMap<String, String>>,
    #[schemars(
        description = "Define your own filters for command output. A project can bring its own filters too."
    )]
    pub filters: Option<BTreeMap<String, Value>>,
    #[serde(skip)]
    pub project_filter_settings: Option<BTreeMap<String, Value>>,
    /// Project-tier `bash.env` values, carried separately so the user-tier map
    /// stays user-only. Only `project_safe_bash` fills this field.
    #[serde(skip)]
    pub project_env: Option<BTreeMap<String, String>>,
    /// User-only: `bash.env` names that are also sent to a `runon` job.
    #[schemars(
        description = "Choose which variables set in bash.env also go to commands on the remote build server."
    )]
    pub runon_env: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawExperimental {
    #[schemars(
        description = "Check Python types with the experimental ty checker as well as Pyright."
    )]
    pub lsp_ty: Option<bool>,
}

impl RawExperimental {
    fn is_empty(&self) -> bool {
        self.lsp_ty.is_none()
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawInspect {
    #[schemars(description = "Let agents run code health checks.")]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(
        description = "Wait up to this many milliseconds for language servers to report errors during a health check."
    )]
    pub diagnostics_timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_u64")]
    #[schemars(description = "Stop one deep code scan after this many milliseconds.")]
    pub tier2_pass_timeout_ms: Option<u64>,
    #[serde(deserialize_with = "deserialize_opt_inspect_categories")]
    #[schemars(with = "Option<InspectCategories>")]
    #[schemars(description = "Choose which kinds of code health checks run.")]
    pub categories: Option<BTreeMap<String, bool>>,
    #[schemars(description = "Duplicate suppression config for the duplicates inspect category.")]
    pub duplicates: Option<RawInspectDuplicates>,
}

impl RawInspect {
    fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.diagnostics_timeout_ms.is_none()
            && self.tier2_pass_timeout_ms.is_none()
            && self.categories.is_none()
            && self.duplicates.is_none()
    }
}

/// Only `expected_mirrors` survives here: `lower_bound`, `discard_cost`, and
/// `anonymize` were accepted-but-never-read knobs (the scanner hardcodes its
/// cost bounds and anonymization rules), so they were removed from the schema
/// rather than wired up.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawInspectDuplicates {
    #[schemars(
        description = "List file pairs that are meant to be copies, so the duplicate check does not report them."
    )]
    pub expected_mirrors: Option<Vec<RawExpectedMirror>>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawExpectedMirror {
    #[schemars(description = "The original files, as a path pattern.")]
    pub source: String,
    #[schemars(description = "Their copies, as a path pattern.")]
    pub mirror: String,
}

impl RawInspectDuplicates {
    fn is_empty(&self) -> bool {
        self.expected_mirrors.is_none()
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawIdle {
    #[schemars(
        description = "Free a folder's search indexes from memory after this many minutes without tool use."
    )]
    pub root_ttl_minutes: Option<Value>,
    #[schemars(
        description = "Delete a checkout's index after it goes unused for this many hours; the next use builds it again. The default is one week."
    )]
    pub checkout_hours: Option<Value>,
}

impl RawIdle {
    fn is_empty(&self) -> bool {
        self.root_ttl_minutes.is_none() && self.checkout_hours.is_none()
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawBridge {
    #[serde(deserialize_with = "deserialize_opt_bridge_request_timeout_ms")]
    #[schemars(
        description = "Fail a request from the plugin to AFT after this many milliseconds; raise it on slow file systems."
    )]
    pub request_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawSubc {
    #[schemars(
        description = "Set the daemon connection file, so the plugin reaches AFT through the daemon instead of starting AFT itself."
    )]
    pub connection_file: Option<String>,
    #[schemars(
        description = "Disconnect from a checkout after its folder goes missing; off by default."
    )]
    pub client_reaper: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawGithub {
    #[schemars(
        description = "Not set: agents write on GitHub as a bot wherever one is connected, and use gh as usual everywhere else. On: they can write only where a bot is connected. Off: they always use your own sign-in."
    )]
    pub shim: Option<bool>,
    #[schemars(
        description = "Enable structured issue:// and pr:// reads. github.write=true also enables this to keep comment ordinals visible."
    )]
    pub read: Option<bool>,
    #[schemars(
        description = "Let agents post and edit comments on issues and pull requests, which also lets them read these."
    )]
    pub write: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawGhShim {
    #[serde(deserialize_with = "deserialize_opt_trimmed_non_empty_string")]
    #[schemars(
        description = "Set the absolute path of the AFT program that runs the managed gh command; by default, the running one."
    )]
    pub binary_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawGit {
    #[serde(deserialize_with = "deserialize_opt_git_co_author")]
    #[schemars(
        description = "Add a co-author to commits that agents make: off, auto, or a Name <email> that you choose."
    )]
    pub co_author: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawPi {
    #[schemars(
        description = "In Pi and OMP, choose whether AFT tools show at the top level or where the host puts them."
    )]
    pub tool_presentation: Option<RawPiToolPresentation>,
    /// Plain Pi asks before outside-project access (default on). A project
    /// tier may turn it on, never off; see `merge_pi_config`.
    #[schemars(description = "In Pi, ask before an AFT tool reaches a path outside the project.")]
    pub external_access_ask: Option<bool>,
}

impl RawPi {
    fn is_empty(&self) -> bool {
        self.tool_presentation.is_none() && self.external_access_ask.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawPiToolPresentation {
    TopLevel,
    HostDefault,
    Unknown(String),
}

impl<'de> Deserialize<'de> for RawPiToolPresentation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "top_level" => Ok(Self::TopLevel),
            "host_default" => Ok(Self::HostDefault),
            other => Ok(Self::Unknown(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawBackup {
    #[schemars(
        description = "Save earlier versions of files so a Fonso can undo changes or restore a checkpoint. Turning this off stops new copies. It does not delete earlier ones. Changes made while it is off cannot be undone with AFT."
    )]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_usize")]
    #[schemars(description = "Set how many undo steps AFT keeps for each file.")]
    pub max_depth: Option<usize>,
    #[schemars(
        description = "Set the largest file, in bytes, that AFT backs up before an edit; zero turns automatic backups off."
    )]
    pub max_file_size: Option<u64>,
}

/// `remote_exec`: whether bash calls may ask to run on the remote build server
/// with `runon`. User tier only, except that a project may turn it off.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawRemoteExec {
    #[schemars(description = "Let agents run commands on a Linux, Windows or macOS build server.")]
    pub enabled: Option<bool>,
    #[schemars(
        description = "Choose the runner that a remote run uses when the agent names none. For Linux, add ,net to request internet access or ,offline to rule it out; otherwise Remote Builds settings decide."
    )]
    pub default_demand: Option<String>,
}

// Read and ignored: Approvals decides which cards need a check. The daemon
// refuses a whole settings file over one unknown key, and earlier versions
// wrote this one, so files that have it must stay valid.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RawApprovals {
    #[schemars(
        description = "Choose whether you verify it's you when you approve file access, a Bash command, a folder request from another computer, or a request to leave the sandbox. This setting does not change prompts from your coding app or approvals for secrets. Default: `tap`."
    )]
    pub card_check: Option<IgnoredCardCheck>,
}

// The values an earlier version could write to `approvals.card_check`.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CardCheck")]
pub enum IgnoredCardCheck {
    Tap,
    TapAndCheck,
}

/// Every entry adds rules to each command's sandbox, so the list is bounded.
const MAX_SANDBOX_WRITE_DENY: usize = 64;

/// Refuse a longer list instead of protecting only part of it.
fn deserialize_write_deny<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<PathBuf>>, D::Error> {
    let paths = Option::<Vec<PathBuf>>::deserialize(deserializer)?;
    if paths
        .as_ref()
        .is_some_and(|paths| paths.len() > MAX_SANDBOX_WRITE_DENY)
    {
        return Err(serde::de::Error::custom(format!(
            "sandbox.write_deny accepts at most {MAX_SANDBOX_WRITE_DENY} folders"
        )));
    }
    Ok(paths)
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawSandbox {
    #[schemars(description = "Choose the sandbox level for each kind of session.")]
    pub profile: Option<RawSandboxRoles>,
    #[schemars(
        description = "List more absolute folders that commands may write to at the Strict level."
    )]
    pub write_allow: Option<Vec<PathBuf>>,
    #[serde(deserialize_with = "deserialize_write_deny")]
    #[schemars(length(max = MAX_SANDBOX_WRITE_DENY))]
    #[schemars(
        description = "List more absolute folders that sandboxed commands may not change. The project itself and folders that you approved stay writable."
    )]
    pub write_deny: Option<Vec<PathBuf>>,
    #[schemars(
        description = "List more absolute paths that agents may not read. File tools always refuse them; commands do when their sandbox is on."
    )]
    pub read_deny: Option<Vec<PathBuf>>,
    #[schemars(
        description = "When on, file tools refuse every path in the CortexKit data folder. A session can still read its own command output, worker checkouts and the staging folder."
    )]
    pub close_cortexkit_data: Option<bool>,
    #[schemars(
        description = "Choose whether a sandboxed main agent needs your approval to run a command outside its sandbox. This setting does not apply to workers. Default: `ask`."
    )]
    pub escape: Option<crate::config::SandboxEscape>,
    #[serde(deserialize_with = "sandbox_programs::deserialize")]
    #[schemars(
        schema_with = "sandbox_programs::schema",
        description = "These programs use your logins or work outside the sandbox. When a Fonso's command starts one, you're asked. Add your own programs, or let one run inside the sandbox without a question."
    )]
    pub programs: Option<BTreeMap<String, SandboxProgramPolicy>>,
    #[schemars(
        description = "Who first sees a worker's request to run one command outside its sandbox. \"Ask the worker's Fonso\" sends it to the Fonso that started the worker when that Fonso's sandbox is looser than the worker's. The Fonso can run the command itself, decline, or pass the request to you, but it can never approve it. Otherwise the request comes to you. A project can choose \"Ask you\" but not \"Ask the worker's Fonso\"."
    )]
    pub worker_escape_route: Option<crate::config::SandboxWorkerEscapeRoute>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawSandboxRoles {
    pub worker: Option<crate::config::SandboxMode>,
    pub head: Option<crate::config::SandboxMode>,
}

/// Raw user-tier standing index configuration. Unlike normally stripped nested
/// fields, unknown entry fields are retained only long enough to emit an
/// explicit warn-and-ignore notice.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawIndex {
    #[schemars(
        description = "List the folders to keep indexed and the indexes to build for each folder."
    )]
    pub roots: Option<Vec<RawIndexRoot>>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct RawIndexRoot {
    #[schemars(description = "The folder to keep indexed.")]
    pub path: Option<String>,
    #[schemars(
        schema_with = "index_root_indexes_schema",
        description = "The indexes to build for this folder."
    )]
    pub indexes: Option<Vec<String>>,
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

/// JSON Schema for `index.roots[].indexes`.
///
/// The resolver accepts exactly the names in [`IndexKind::ALL`]
/// (see `resolve_index_config`); unknown names stay a resolution-time
/// `invalid_index_roots` warning. Listing the names here only lets the
/// Settings page show a fixed choice; parsing keeps the raw strings so
/// resolution keeps its warn-and-ignore behavior.
fn index_root_indexes_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = <Vec<String> as schemars::JsonSchema>::json_schema(generator);
    let allowed: Vec<serde_json::Value> = crate::config::IndexKind::ALL
        .iter()
        .map(|kind| serde_json::Value::String(kind.as_str().to_owned()))
        .collect();
    if let Some(items) = schema.get_mut("items") {
        items
            .as_object_mut()
            .expect("index names schema")
            .insert("enum".to_string(), serde_json::Value::Array(allowed));
    }
    schema
}

/// Resolve raw user/project config tiers into the flat core [`Config`].
///
/// Empty input is NOT special-cased: no config file is equivalent to an empty
/// config object, so it still flows through the resolver and picks up the bash
/// surface default (recommended ⇒ bash on), matching the plugins' local decisions.
pub fn resolve_config(tiers: &[ConfigTier]) -> ResolveResult {
    resolve_config_for_harness(tiers, None)
}

/// Resolve tiers for one active harness. Each tier applies its matching harness
/// object before crossing the user/project trust boundary.
pub fn resolve_config_for_harness(
    tiers: &[ConfigTier],
    harness: Option<&Harness>,
) -> ResolveResult {
    resolve_config_for_mode(tiers, harness, ConfigMode::Standalone)
}

/// Resolve sandbox settings for every harness that can have different
/// settings in these tiers. An unreadable tier or any diagnostic makes the
/// complete set unusable as a bound on sandbox authority.
pub fn resolve_sandbox_for_all_harnesses(
    tiers: &[ConfigTier],
    mode: ConfigMode<'_>,
) -> Result<Vec<(Option<Harness>, crate::config::SandboxConfig)>, String> {
    let mut labels = BTreeSet::new();
    for tier in tiers {
        let document = parsed::parse_config_object(tier)?;
        if let Some(harnesses) = document.get("harnesses").filter(|value| !value.is_null()) {
            let harnesses = harnesses
                .as_object()
                .ok_or_else(|| format!("{}: harnesses is not an object", tier.source))?;
            labels.extend(
                harnesses
                    .keys()
                    .filter(|label| label.starts_with("mcp:") || label.starts_with("fed:"))
                    .cloned(),
            );
        }
    }
    let mut harnesses = vec![
        None,
        Some(Harness::Opencode),
        Some(Harness::Pi),
        Some(Harness::Runner),
    ];
    for label in labels {
        let harness = label
            .parse::<Harness>()
            .map_err(|error| error.to_string())?;
        if harness.wire_label() != label {
            return Err(format!("noncanonical harness label: {label}"));
        }
        harnesses.push(Some(harness));
    }
    harnesses
        .into_iter()
        .map(|harness| {
            let resolved = resolve_config_for_mode(tiers, harness.as_ref(), mode);
            if let Some(error) = resolved.errors.into_iter().next() {
                return Err(error);
            }
            // An unset provider setting cannot change the sandbox's write bound.
            if let Some(warning) = resolved
                .warnings
                .into_iter()
                .find(|warning| warning.code != provider_env::MISSING_WARNING)
            {
                return Err(warning.message);
            }
            Ok((harness, resolved.config.sandbox))
        })
        .collect()
}

/// Runtime mode is independent of the harness and cannot be set by config tiers.
#[derive(Clone, Copy)]
pub enum ConfigMode<'a> {
    Standalone,
    /// The running daemon's connection file, when available to this caller.
    Subc(Option<&'a Path>),
}

impl<'a> ConfigMode<'a> {
    pub fn from_daemon_connection(connection_file: Option<&'a Path>) -> Self {
        match connection_file {
            Some(path) => Self::Subc(Some(path)),
            None => Self::Standalone,
        }
    }
}

pub fn resolve_config_for_mode(
    tiers: &[ConfigTier],
    harness: Option<&Harness>,
    mode: ConfigMode<'_>,
) -> ResolveResult {
    let documents: Vec<_> = tiers.iter().map(ParsedConfigDocument::new).collect();
    resolve_parsed_config_for_harness(tiers.iter().zip(&documents), harness, mode)
}

/// Setup and cache maintenance do not use providers and can run for either
/// runtime. Validate credential reference syntax and tier, but not runtime mode.
#[doc(hidden)]
pub fn resolve_config_for_maintenance(
    tiers: &[ConfigTier],
    harness: Option<&Harness>,
) -> ResolveResult {
    let documents: Vec<_> = tiers.iter().map(ParsedConfigDocument::new).collect();
    resolve_parsed_config(
        tiers.iter().zip(&documents),
        harness,
        ConfigMode::Standalone,
        false,
    )
}

pub(crate) fn resolve_parsed_config_for_harness<'a>(
    tiers: impl Iterator<Item = (&'a ConfigTier, &'a ParsedConfigDocument)> + Clone,
    harness: Option<&Harness>,
    mode: ConfigMode<'_>,
) -> ResolveResult {
    resolve_parsed_config(tiers, harness, mode, true)
}

fn resolve_parsed_config<'a>(
    tiers: impl Iterator<Item = (&'a ConfigTier, &'a ParsedConfigDocument)> + Clone,
    harness: Option<&Harness>,
    mode: ConfigMode<'_>,
    check_provider_mode: bool,
) -> ResolveResult {
    let mut merged = RawAftConfig::default();
    let mut lsp_user_max_servers = 8;
    let mut lsp_user_worker_rust_analyzers = crate::config::DEFAULT_WORKER_RUST_ANALYZERS;
    let mut user_head = None;
    let mut dropped = Vec::new();
    let mut warnings = Vec::new();

    // User-only refusals apply after the file loader has attempted its rewrite.
    // Project files keep loading: their retired names are translated or dropped
    // with a notice (see `removed_config_key_errors_for_file`).
    let errors = tiers
        .clone()
        .find_map(|(_, doc)| (!doc.removed_keys.is_empty()).then(|| doc.removed_keys.clone()))
        .unwrap_or_default();
    if !errors.is_empty() {
        return ResolveResult {
            config: rejected_cache_config(tiers, Config::default(), &errors),
            dropped,
            warnings,
            errors,
        };
    }

    let mut parsed = Vec::with_capacity(tiers.size_hint().0);
    for (tier, doc) in tiers.clone() {
        let outcome = match parse_tier_document(tier, doc, harness, &mut warnings, &mut dropped) {
            Ok(outcome) => outcome,
            Err(errors) => {
                // A rejected candidate still records where caches belong, or
                // that the user file leaves it unknown, so caches stay off
                // rather than falling back to the storage root.
                let config = cache_location_checked_config(tiers.clone(), &mut warnings);
                return ResolveResult {
                    config: rejected_cache_config(tiers, config, &errors),
                    dropped,
                    warnings,
                    errors,
                };
            }
        };
        let (raw, translation) = outcome;
        if translation.legacy_input {
            log_retired_keys_once(tier, &translation);
        }
        for warning in translation.warnings {
            // Migration notices are delivered once per identity by the host
            // plugin or CLI; the engine only records them in its log so the
            // same notice is not re-delivered on every configure. A
            // superseded-legacy note describes a file that is already fixed
            // (it only keeps a runtime gate), so it is logged once per process
            // for the same file and text instead of on every configure.
            if warning.code == "superseded_legacy_config"
                && !first_superseded_note(&tier.source, &warning.key, &warning.message)
            {
                continue;
            }
            crate::slog_info!(
                "config {} [{}]: {} ({})",
                tier.tier,
                warning.key,
                warning.message,
                warning.code
            );
        }
        parsed.push((
            tier,
            raw,
            local_history::written_switches(tier, doc, harness),
        ));
    }

    // The absent-base default applies exactly once, to the user base, before
    // any harness override or tier merge. No user file behaves like `{}`.
    let default_disabled = || {
        feature_config::DEFAULT_DISABLED_TOOLS
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>()
    };
    if !parsed.iter().any(|(tier, _, _)| tier.tier == "user") {
        merged.disabled_tools = Some(default_disabled());
    }

    let mut history_ceiling = false;
    for (tier, mut raw, (base_switch, host_switch)) in parsed {
        let is_user = tier.tier == "user";
        if is_user && raw.disabled_tools.is_none() {
            raw.disabled_tools = Some(default_disabled());
        }
        let tier_kind = if is_user {
            crate::bash_env::BashEnvTier::User
        } else {
            crate::bash_env::BashEnvTier::Project
        };
        // Refuse a bad nixfmt pair in this file's own map before the active
        // harness block can replace that map, so the file that wrote the pair
        // still gets the warning. The post-merge call below covers whatever
        // map survives the override.
        sanitize_formatter_map(&mut raw, "formatter", &tier.tier, &mut warnings);
        let harness_refusal = apply_harness_override(
            &mut raw,
            harness,
            tier,
            is_user,
            tier_kind,
            &mut warnings,
            &mut dropped,
        );
        if let Some(error) =
            harness_refusal.or_else(|| raw_bash_env_refusal(&raw, tier, tier_kind, None))
        {
            let errors = vec![error];
            return ResolveResult {
                config: rejected_cache_config(tiers, Config::default(), &errors),
                dropped,
                warnings,
                errors,
            };
        }
        if let Some(RawEditMode::Unknown(value)) = raw.edit_mode.as_ref() {
            warnings.push(ConfigWarning {
                code: "invalid_edit_mode",
                key: "edit_mode",
                tier: tier.tier.clone(),
                value: value.clone(),
                message: format!("Unknown edit_mode value {value:?}; falling back to \"default\""),
            });
        }

        // Refuse a bad nixfmt pair per config file, before this tier merges
        // into the accumulated map: dropping the entry here keeps the file's
        // other formatter keys alive and lets a lower file's value for that
        // language survive (a post-merge removal would erase both).
        sanitize_formatter_map(&mut raw, "formatter", &tier.tier, &mut warnings);

        if is_user {
            history_ceiling |= base_switch == SwitchValue::Value(false);
            if matches!(base_switch, SwitchValue::Unusable)
                || matches!(
                    host_switch,
                    SwitchValue::Value(false) | SwitchValue::Unusable
                )
            {
                raw.backup.get_or_insert_with(RawBackup::default).enabled = Some(false);
            }
            user_head = user_head.or(raw
                .sandbox
                .as_ref()
                .and_then(|s| s.profile.as_ref())
                .and_then(|p| p.head));
            if let Some(escape) = raw.sandbox.as_ref().and_then(|sandbox| sandbox.escape) {
                merged
                    .sandbox
                    .get_or_insert_with(RawSandbox::default)
                    .escape = Some(escape);
            }
            if let Some(programs) = raw
                .sandbox
                .as_mut()
                .and_then(|sandbox| sandbox.programs.take())
            {
                merged
                    .sandbox
                    .get_or_insert_with(RawSandbox::default)
                    .programs = Some(programs);
            }
            if let Some(close) = raw.sandbox.as_ref().and_then(|s| s.close_cortexkit_data) {
                merged
                    .sandbox
                    .get_or_insert_with(RawSandbox::default)
                    .close_cortexkit_data = Some(close);
            }
            if let Some(route) = raw
                .sandbox
                .as_ref()
                .and_then(|sandbox| sandbox.worker_escape_route)
            {
                merged
                    .sandbox
                    .get_or_insert_with(RawSandbox::default)
                    .worker_escape_route = Some(route);
            }
            merge_trusted_config(&mut merged, raw);
            lsp_user_max_servers = merged
                .lsp
                .as_ref()
                .and_then(|lsp| lsp.max_servers)
                .unwrap_or(8);
            lsp_user_worker_rust_analyzers = worker_rust_analyzer_limit(merged.lsp.as_ref());
        } else {
            record_project_drops(&raw, &tier.tier, &mut dropped);
            record_resource_loosening(&merged, &raw, &tier.tier, &mut dropped);
            merge_project_config(&mut merged, raw);
        }
    }

    if history_ceiling {
        merged.backup.get_or_insert_with(RawBackup::default).enabled = Some(false);
    }
    let mut config = cache_location_checked_config(tiers.clone(), &mut warnings);
    let mut errors = apply_resolved_config(&merged, &mut config, &mut warnings, mode)
        .err()
        .unwrap_or_default();
    config.sandbox.profile_explicit.head_off_from_project = user_head.is_none()
        && config.sandbox.profile_explicit.head
        && config.sandbox.profile.head == crate::config::SandboxMode::Off;
    if matches!(harness, Some(Harness::Runner)) {
        // In the CortexKit stack the persona alone picks a session's tools, so
        // runner sessions apply neither the user's list nor the built-in
        // default. The OpenCode and Pi plugins keep applying both.
        config.disabled_tools.clear();
        config.aft_search_registered = config.tool_registered("aft_search");
    }
    if errors.is_empty() && check_provider_mode {
        errors = provider_key_mode_errors(&config, mode);
    }
    if !errors.is_empty() {
        return ResolveResult {
            config: rejected_cache_config(tiers, config, &errors),
            dropped,
            warnings,
            errors,
        };
    }
    if check_provider_mode {
        provider_env::resolve(&mut config, &mut warnings);
    }
    config.index = resolve_index_config(merged.index.as_ref(), &mut warnings);
    config.lsp_user_max_servers = Some(lsp_user_max_servers);
    config.lsp_user_worker_rust_analyzers = Some(lsp_user_worker_rust_analyzers);
    let cache_dir = merged.storage.and_then(|storage| storage.cache_dir);
    if let Some(RawCacheDir::Dir { path: raw }) = cache_dir.as_ref() {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from);
        match crate::config::expand_cache_dir_path(raw, home.as_deref()) {
            Ok(path) => config.cache_dir = Some(path),
            Err(error) => {
                let path = std::path::PathBuf::from(raw);
                config.cache_dir = Some(path.clone());
                config.cache_unavailable = Some(error.clone());
                warnings.push(crate::cache_location::unavailable_warning(&path, &error));
            }
        }
    }
    config.cache_dir_opt_out = matches!(cache_dir, Some(RawCacheDir::MainDisk {}));
    config.idle = resolve_idle_config(merged.idle.as_ref(), &mut warnings);
    let resolved = serde_json::to_value(&config).unwrap_or(Value::Null);
    if let Err(invalid) = feature_config::validate_resolved_config(&resolved) {
        return ResolveResult {
            config: rejected_cache_config(tiers, config, &invalid),
            dropped,
            warnings,
            errors: invalid,
        };
    }
    let errors = config
        .cache_config_unknown
        .as_ref()
        .filter(|reason| reason.contains("unknown field"))
        .and_then(|reason| {
            // The warning retains the source and section. Keep rejection codes
            // independent of file paths so every config loader agrees on them.
            let (_, detail) = reason.split_once("unknown field `")?;
            let key = detail.split('`').next().unwrap_or_default();
            Some(vec![format!("invalid_cache_config: unknown field `{key}`")])
        })
        .unwrap_or_default();
    ResolveResult {
        config,
        dropped,
        warnings,
        errors,
    }
}

/// A default config carrying the user tier's cache-location verdict: when the
/// user file is unreadable or its storage section invalid, the cache location
/// is unknown and a `cache_dir_config_unknown` warning says so.
fn cache_location_checked_config<'a>(
    mut tiers: impl Iterator<Item = (&'a ConfigTier, &'a ParsedConfigDocument)>,
    warnings: &mut Vec<ConfigWarning>,
) -> Config {
    let mut config = Config::default();
    config.cache_config_unknown = tiers.find_map(|(_, doc)| doc.cache_location_error.clone());
    if let Some(reason) = &config.cache_config_unknown {
        warnings.push(ConfigWarning {
            code: "cache_dir_config_unknown", key: "storage.cache_dir", tier: "user".into(),
            value: "unknown".into(),
            message: format!("User configuration is unreadable or invalid ({reason}); AFT is running without its caches until the configuration is valid."),
        });
    }
    config
}

fn rejected_cache_config<'a>(
    tiers: impl Iterator<Item = (&'a ConfigTier, &'a ParsedConfigDocument)>,
    mut config: Config,
    errors: &[String],
) -> Config {
    if config.cache_dir.is_none() {
        // Read only `storage.cache_dir` from the user document itself: the
        // candidate was rejected, possibly for another section, so the tier
        // as a whole may not parse.
        let mut choice = None;
        for next in tiers.filter_map(|(_, doc)| doc.cache_choice_after_rejection.clone()) {
            merge_cache_dir(&mut choice, next);
        }
        match choice {
            Some(RawCacheDir::Dir { path: raw }) => {
                let home = std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(std::path::PathBuf::from);
                config.cache_dir = Some(
                    crate::config::expand_cache_dir_path(&raw, home.as_deref())
                        .unwrap_or_else(|_| std::path::PathBuf::from(raw)),
                );
            }
            Some(RawCacheDir::MainDisk {}) => config.cache_dir_opt_out = true,
            Some(RawCacheDir::Default {}) | None => {}
        }
    }
    config
        .cache_config_unknown
        .get_or_insert_with(|| format!("configuration rejected: {}", errors.join(", ")));
    config
}

/// Resolve raw config tiers into the core-domain config and RESET it onto an
/// existing `base`, preserving only `base`'s process-state fields (storage_dir,
/// harness, bash_permissions, …). This is the configure-path entry.
///
/// RESET, not overlay: the core-domain config is rebuilt from DEFAULT + the
/// supplied tiers, so a field absent from the tiers returns to its default —
/// it NEVER keeps `base`'s prior value. This closes a cross-bind privilege
/// escalation: under the subc daemon a single `AppContext` per project root is
/// shared across harness identities, and `configure` seeds `base` from the
/// previous bind's config. With the old overlay semantics, a later low-trust
/// bind (e.g. `mcp:*` or `fed:*`) that omitted a field inherited an earlier high-trust
/// bind's capability for it (confirmed on the wire: `url_fetch_allow_private`
/// SSRF, and `lsp_servers` arbitrary-binary). Reset-onto-default makes the
/// resolved core config a pure function of this bind's own tiers and harness.
///
/// Parity-safe by construction: this routes through [`resolve_config_for_harness`]
/// (the same harness-aware path the cross-language parity gate validates), which builds onto
/// `Config::default()` — so reset-onto-default == overlay-onto-default there and
/// no parity/unit fixture changes. Only this configure path, seeded from a prior
/// config, changes behavior — which is exactly the leak site.
///
/// Process-state fields are not part of `RawAftConfig`; they are carried from
/// `base` here and re-applied by `handle_configure`'s flat-param parsing
/// afterwards, so plugin-mode behavior is unchanged (the plugin re-sends them on
/// every configure). They are also unreachable as a subc escalation vector: a
/// subc RouteBind sends only `config:[tiers]`, never the flat process-state
/// params, so they stay at default for every subc bind regardless.
pub fn resolve_config_onto(tiers: &[ConfigTier], base: &mut Config) -> Vec<DroppedKey> {
    resolve_config_onto_with_diagnostics(tiers, base).dropped
}

/// Resolve configuration for the active harness into `base`, replacing
/// configurable fields while retaining fields that describe the running process.
pub fn resolve_config_onto_for_harness(
    tiers: &[ConfigTier],
    harness: &Harness,
    base: &mut Config,
) -> Vec<DroppedKey> {
    resolve_config_onto_with_diagnostics_for_harness(tiers, Some(harness), base).dropped
}

/// Reset a runtime config while retaining both trust-boundary drops and
/// non-fatal value warnings for the configure response.
pub fn resolve_config_onto_with_diagnostics(
    tiers: &[ConfigTier],
    base: &mut Config,
) -> ResolveDiagnostics {
    resolve_config_onto_with_diagnostics_for_harness(tiers, None, base)
}

/// Harness-aware variant of [`resolve_config_onto_with_diagnostics`].
pub fn resolve_config_onto_with_diagnostics_for_harness(
    tiers: &[ConfigTier],
    harness: Option<&Harness>,
    base: &mut Config,
) -> ResolveDiagnostics {
    resolve_config_onto_with_diagnostics_for_mode(tiers, harness, base, ConfigMode::Standalone)
}

pub fn resolve_config_onto_with_diagnostics_for_mode(
    tiers: &[ConfigTier],
    harness: Option<&Harness>,
    base: &mut Config,
    mode: ConfigMode<'_>,
) -> ResolveDiagnostics {
    let ResolveResult {
        mut config,
        dropped,
        warnings,
        errors,
    } = resolve_config_for_mode(tiers, harness, mode);
    if !errors.is_empty() {
        // A rejected candidate never publishes: the caller keeps its last-good
        // configuration.
        return ResolveDiagnostics {
            dropped,
            warnings,
            errors,
        };
    }
    carry_process_state(base, &mut config);
    *base = config;
    ResolveDiagnostics {
        dropped,
        warnings,
        errors,
    }
}

/// Carry the process-state (non-`RawAftConfig`) fields from `base` onto a
/// freshly-resolved core config. EVERY `Config` field not copied here is
/// core-domain and intentionally comes from the resolved tiers (reset). Keeping
/// this list complete is load-bearing: a core field accidentally copied here
/// would re-introduce cross-bind inheritance for it.
fn carry_process_state(base: &Config, resolved: &mut Config) {
    resolved.project_root = base.project_root.clone();
    resolved.harness = base.harness.clone();
    resolved.validation_depth = base.validation_depth;
    resolved.max_symbol_depth = base.max_symbol_depth;
    resolved.diagnostic_cache_size = base.diagnostic_cache_size;
    resolved.max_background_bash_tasks = base.max_background_bash_tasks;
    resolved.bash_permissions = base.bash_permissions;
    resolved.search_index_max_file_size = base.search_index_max_file_size;
    resolved.storage_dir = base.storage_dir.clone();
    resolved.storage_lease = base.storage_lease.clone();
}

/// Log, once per config file and set of retired and removed keys in this
/// process, that a tier's retired keys were translated in memory and which
/// removed keys it still sets. Reloads and repeated binds of the same root
/// therefore do not repeat it. The host plugin delivers the user-facing
/// notice; the user file's automatic rewrite reports its own.
fn log_retired_keys_once(tier: &ConfigTier, translation: &feature_config::DocumentTranslation) {
    let keys = translation
        .retired_keys
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if !first_superseded_note(&tier.source, "retired_keys", &keys) {
        return;
    }
    let notice = if tier.tier == "user" {
        let mut parts = Vec::new();
        if translation.legacy_input {
            parts.push(format!(
                "{} uses retired keys ({}); AFT applied their current equivalents in memory",
                tier.source,
                translation.retired_keys.join(", ")
            ));
        }
        parts.retain(|part| !part.is_empty());
        parts.join(". ")
    } else {
        feature_config::project_retired_keys_notice(&tier.source, translation)
    };
    crate::slog_warn!("config {}: {}", tier.tier, notice);
}

/// Whether this note (keyed by file, key and text) is new to this process.
fn first_superseded_note(source: &str, key: &str, message: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SEEN.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(format!("{source}\u{0}{key}\u{0}{message}"))
}

#[cfg(test)]
fn parse_tier(
    tier: &ConfigTier,
    harness: Option<&Harness>,
    warnings: &mut Vec<ConfigWarning>,
    dropped: &mut Vec<DroppedKey>,
) -> Result<(RawAftConfig, feature_config::DocumentTranslation), Vec<String>> {
    parse_tier_document(
        tier,
        &ParsedConfigDocument::new(tier),
        harness,
        warnings,
        dropped,
    )
}

fn parse_tier_document(
    tier: &ConfigTier,
    doc: &ParsedConfigDocument,
    harness: Option<&Harness>,
    warnings: &mut Vec<ConfigWarning>,
    dropped: &mut Vec<DroppedKey>,
) -> Result<(RawAftConfig, feature_config::DocumentTranslation), Vec<String>> {
    let (mut map, translation) = doc
        .translated
        .clone()
        .ok_or_else(|| vec!["invalid_config_document".to_string()])?;
    sandbox_programs::drop_overrides(&mut map, tier, dropped);
    // Machine limits cannot be selected by repositories or harness blocks.
    // Drop even malformed values before validating neighbouring security keys.
    if tier.tier != "user" && map.remove("memory").is_some() {
        push_drop(dropped, "memory", &tier.tier, USER_ONLY_REASON);
    }
    if let Some(blocks) = map.get_mut("harnesses").and_then(Value::as_object_mut) {
        for block in blocks.values_mut().filter_map(Value::as_object_mut) {
            if block.remove("memory").is_some() {
                push_drop(dropped, "memory", &tier.tier, USER_ONLY_REASON);
            }
        }
    }
    normalize_config_for_harness(&mut map, harness);

    let active_harness = harness.map(Harness::wire_label);
    let mut key_errors = handle_provider_config_keys(&mut map, tier, dropped);
    if let Some(block) = active_harness.as_ref().and_then(|label| {
        map.get_mut("harnesses")?
            .as_object_mut()?
            .get_mut(label)?
            .as_object_mut()
    }) {
        key_errors.extend(handle_provider_config_keys(block, tier, dropped));
    }
    if !key_errors.is_empty() {
        return Err(key_errors);
    }

    let security_errors = malformed_security_config_errors(&map, harness);
    if !security_errors.is_empty() {
        return Err(security_errors);
    }
    if let Some(path) = feature_config::settings_shape::null_path(&map) {
        return Err(vec![format!("invalid_config_null:{path}")]);
    }
    if tier.tier == "user" {
        let malformed_choice = |block: &Map<String, Value>| {
            block
                .get("storage")
                .and_then(|storage| storage.get("cache_dir"))
                .filter(|choice| choice.is_object())
                .is_some_and(|choice| {
                    serde_json::from_value::<RawCacheDir>(choice.clone()).is_err()
                })
        };
        if malformed_choice(&map)
            || map
                .get("harnesses")
                .and_then(Value::as_object)
                .is_some_and(|blocks| {
                    blocks
                        .values()
                        .filter_map(Value::as_object)
                        .any(malformed_choice)
                })
        {
            return Err(vec!["invalid_cache_config: storage.cache_dir".into()]);
        }
    }

    let raw = match serde_json::from_value::<RawAftConfig>(Value::Object(map.clone())) {
        Ok(config) => config,
        Err(_) => parse_config_partially(map, tier, warnings),
    };
    Ok((raw, translation))
}

fn handle_provider_config_keys(
    map: &mut Map<String, Value>,
    tier: &ConfigTier,
    dropped: &mut Vec<DroppedKey>,
) -> Vec<String> {
    let mut errors = Vec::new();
    check_provider_config_key(
        "semantic",
        map.get_mut("semantic"),
        tier,
        dropped,
        &mut errors,
    );
    check_provider_config_key(
        "search.rerank",
        map.get_mut("search")
            .and_then(|value| value.get_mut("rerank")),
        tier,
        dropped,
        &mut errors,
    );
    errors
}

fn check_provider_config_key(
    prefix: &str,
    block: Option<&mut Value>,
    tier: &ConfigTier,
    dropped: &mut Vec<DroppedKey>,
    errors: &mut Vec<String>,
) {
    let Some(block) = block.and_then(Value::as_object_mut) else {
        return;
    };
    if tier.tier != "user" {
        if block.remove("api_key").is_some() {
            push_drop(
                dropped,
                &format!("{prefix}.api_key"),
                &tier.tier,
                USER_ONLY_REASON,
            );
        }
        if block.remove("api_key_env").is_some() {
            let reason = if prefix == "semantic" {
                SEMANTIC_SECRET_REASON
            } else {
                RERANK_PROJECT_REASON
            };
            push_drop(
                dropped,
                &format!("{prefix}.api_key_env"),
                &tier.tier,
                reason,
            );
        }
    } else if block
        .get("api_key")
        .is_some_and(|value| value.as_str().and_then(ApiKeyReference::parse).is_none())
    {
        errors.push(format!("{prefix}.api_key: {}", VaultApiKey::INVALID));
    }
}

// Old host plugins share the settings file. Ignore their host-only keys on the other host.
const OPENCODE_ONLY_CONFIG_KEYS: &[&str] = &["auto_update"];
const PI_ONLY_CONFIG_KEYS: &[&str] = &[];

fn harness_ignored_config_keys(harness: Option<&Harness>) -> &'static [&'static str] {
    match harness {
        Some(Harness::Pi) => OPENCODE_ONLY_CONFIG_KEYS,
        Some(Harness::Opencode) => PI_ONLY_CONFIG_KEYS,
        _ => &[],
    }
}

fn normalize_config_for_harness(map: &mut Map<String, Value>, harness: Option<&Harness>) {
    let ignored = harness_ignored_config_keys(harness);
    for key in ignored {
        map.remove(*key);
    }
    let Some(harness) = harness else { return };
    let Some(block) = map
        .get_mut("harnesses")
        .and_then(Value::as_object_mut)
        .and_then(|blocks| blocks.get_mut(&harness.wire_label()))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    // Remove ignored fields before validation so valid security settings in the
    // same active harness block are preserved.
    // Other harness blocks remain opaque, just as they do in the host plugins.
    for key in ignored {
        block.remove(*key);
    }
}

// `storage` is deliberately not listed: a malformed `storage.cache_dir` weakens
// no protection; it turns caches off (`cache_config_unknown`) and warns.
fn security_config_section(key: &str, harness: Option<&Harness>) -> bool {
    if harness_ignored_config_keys(harness).contains(&key) {
        return false;
    }
    matches!(
        key,
        "file_access"
            | "approvals"
            | "url_fetch_allow_private"
            | "sandbox"
            | "indexes"
            | "index"
            | "remote_exec"
            | "disabled_tools"
            | "bash"
            | "lsp"
            | "semantic"
            | "search"
            | "subc"
            | "opencode"
            | "github"
            | "gh_shim"
            | "auto_update"
    )
}

fn malformed_security_config_errors(
    map: &Map<String, Value>,
    harness: Option<&Harness>,
) -> Vec<String> {
    let mut errors = Vec::new();
    for (key, value) in map {
        if !security_config_section(key, harness) {
            continue;
        }
        let mut field = Map::new();
        field.insert(key.clone(), value.clone());
        if value.is_null() || serde_json::from_value::<RawAftConfig>(Value::Object(field)).is_err()
        {
            errors.push(format!("invalid_security_config:{key}"));
        }
    }
    if let Some(harness) = harness {
        let label = harness.wire_label();
        if let Some(blocks) = map.get("harnesses") {
            match blocks.as_object() {
                None => errors.push("invalid_security_config:harnesses".into()),
                Some(blocks) => {
                    if let Some(block) = blocks.get(&label) {
                        if let Some(block) = block.as_object() {
                            let mut block = block.clone();
                            block.remove("harnesses");
                            let invalid: Vec<_> = block
                                .iter()
                                .filter_map(|(key, value)| {
                                    let mut field = Map::new();
                                    field.insert(key.clone(), value.clone());
                                    (value.is_null()
                                        || serde_json::from_value::<RawAftConfig>(Value::Object(
                                            field,
                                        ))
                                        .is_err())
                                    .then_some(key)
                                })
                                .collect();
                            let invalid_security: Vec<_> = invalid
                                .iter()
                                .filter(|key| security_config_section(key, Some(harness)))
                                .collect();
                            if !invalid_security.is_empty() {
                                errors.extend(invalid_security.into_iter().map(|key| {
                                    format!("invalid_security_config:harnesses.{label}.{key}")
                                }));
                            } else if !invalid.is_empty()
                                && block
                                    .keys()
                                    .any(|key| security_config_section(key, Some(harness)))
                            {
                                // A strict harness parse would discard the whole block,
                                // including its otherwise-valid explicit hardening.
                                errors.push(format!("invalid_security_config:harnesses.{label}"));
                            }
                        } else {
                            errors.push(format!("invalid_security_config:harnesses.{label}"));
                        }
                    }
                }
            }
        }
    }
    errors.sort();
    errors.dedup();
    errors
}

fn parse_cache_dir(value: Value) -> serde_json::Result<RawCacheDir> {
    let canonical = feature_config::settings_shape::cache_dir_replacement(&value)
        .map_or(value, |(replacement, _)| replacement);
    serde_json::from_value(canonical)
}

fn merge_cache_dir(base: &mut Option<RawCacheDir>, next: RawCacheDir) {
    // When multiple user tiers are supplied, a path used to take precedence
    // over a null opt-out, and an omitted setting never hid either choice.
    if base.is_none()
        || matches!(next, RawCacheDir::Dir { .. })
        || (matches!(next, RawCacheDir::MainDisk {})
            && !matches!(base, Some(RawCacheDir::Dir { .. })))
    {
        *base = Some(next);
    }
}

/// Recognize storage-section typos without making unrelated user keys strict.
pub(crate) fn storage_like_key(key: &str, value: Option<&Value>) -> bool {
    // This is a distinct process-state field, not a misspelled cache selector.
    if key == "storage_dir" {
        return false;
    }
    let normalized: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if normalized.starts_with("storage") || matches!(normalized.as_str(), "cachedir" | "cacheroot")
    {
        return true;
    }
    if value
        .and_then(Value::as_object)
        .is_some_and(|fields| fields.contains_key("cache_dir"))
    {
        return true;
    }
    let target = b"storage";
    if normalized.len().abs_diff(target.len()) > 2 {
        return false;
    }
    let mut row: Vec<usize> = (0..=target.len()).collect();
    for (i, byte) in normalized.bytes().enumerate() {
        let mut next = vec![i + 1];
        for (j, expected) in target.iter().enumerate() {
            next.push(
                (row[j] + usize::from(byte != *expected))
                    .min(row[j + 1] + 1)
                    .min(next[j] + 1),
            );
        }
        row = next;
    }
    row[target.len()] <= 2
}

/// Why a user tier leaves its cache location unknown. Storage sections and
/// storage-like typos fail closed; unrelated unknown keys retain partial parsing.
pub fn cache_location_config_error(tier: &ConfigTier) -> Option<String> {
    match parsed::parse_config_object(tier) {
        Ok(map) => cache_location_error_for_map(tier, &map),
        Err(error) => Some(error),
    }
}

fn cache_location_error_for_map(tier: &ConfigTier, map: &Map<String, Value>) -> Option<String> {
    if let Some(error) = feature_config::removed_config_key_errors(map)
        .into_iter()
        .find(|error| error.contains("storage"))
    {
        return Some(format!(
            "{} has a removed storage setting: {error}",
            tier.source
        ));
    }
    let unknown_key = |map: &Map<String, Value>| -> Option<String> {
        let mut map = map.clone();
        feature_config::translate_document(&mut map, feature_config::DocumentTier::User);
        map.keys().find_map(|key| {
            // Validate the name independently of its value: an invalid known
            // setting must not hide a misspelled storage key later in the file.
            let field = Map::from_iter([(key.clone(), Value::Null)]);
            serde_json::from_value::<RawAftConfig>(Value::Object(field))
                .err()
                .map(|error| error.to_string())
                .filter(|error| {
                    error.starts_with("unknown field") && storage_like_key(key, map.get(key))
                })
        })
    };
    if let Some(error) = unknown_key(map) {
        return Some(format!("{} has an invalid setting: {error}", tier.source));
    }
    // Stricter than the resolver's RawStorage: a misspelled key inside
    // storage (for example `cachedir`) would otherwise leave cache_dir unset
    // and quietly put caches back on the storage root.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct StrictStorage {
        cache_dir: Option<RawCacheDir>,
    }
    let invalid_storage = |section: &Value| -> Option<String> {
        if section.is_null() {
            return None;
        }
        if let Some(key) = section
            .as_object()
            .and_then(|fields| fields.keys().find(|key| key.as_str() != "cache_dir"))
        {
            return Some(format!("unknown field `{key}`, expected `cache_dir`"));
        }
        let mut section = section.clone();
        if let Some(cache_dir) = section.get_mut("cache_dir") {
            if let Some((replacement, _)) =
                feature_config::settings_shape::cache_dir_replacement(cache_dir)
            {
                *cache_dir = replacement;
            }
        }
        serde_json::from_value::<StrictStorage>(section)
            .err()
            .map(|error| error.to_string())
    };
    if let Some(error) = map.get("storage").and_then(invalid_storage) {
        return Some(format!(
            "{} has an invalid storage section: {error}",
            tier.source
        ));
    }
    if let Some(Value::Object(harnesses)) = map.get("harnesses") {
        for (name, block) in harnesses {
            if let Some(error) = block.as_object().and_then(unknown_key) {
                return Some(format!(
                    "{} has an invalid harnesses.{name} setting: {error}",
                    tier.source
                ));
            }
            if let Some(error) = block.get("storage").and_then(invalid_storage) {
                return Some(format!(
                    "{} has an invalid harnesses.{name}.storage section: {error}",
                    tier.source
                ));
            }
        }
    }
    None
}

/// Return why a tier would be accepted only by the lenient resolver, or
/// `None` when it passes strict validation.
///
/// Initial configuration rejects malformed security-sensitive settings and
/// reports discarded nonsecurity settings. A live reload rejects every schema
/// error: a typo must not reset
/// a key (possibly a security key the harness block set) to its default while
/// the root stays bound, so the reload calls this first and keeps the last
/// valid configuration instead. Names retired in 0.62 or earlier are refused,
/// and the more recently retired keys are translated first, exactly as the
/// resolver translates them, so they never count as invalid here.
pub fn strict_tier_error(tier: &ConfigTier, harness: Option<&Harness>) -> Option<String> {
    let stripped = strip_jsonc(&tier.doc);
    let value = match serde_json::from_str::<Value>(&stripped) {
        Ok(value) => value,
        Err(error) => return Some(format!("{} does not parse: {error}", tier.source)),
    };
    let Value::Object(mut map) = value else {
        return Some(format!("{} is not a JSON object", tier.source));
    };
    // As in resolution, a long-retired name refuses only the user config.
    let removed = feature_config::removed_config_key_errors_for_file(&map, tier.tier == "user");
    if !removed.is_empty() {
        return Some(removed.join(", "));
    }
    let document_tier = if tier.tier == "user" {
        feature_config::DocumentTier::User
    } else {
        feature_config::DocumentTier::Project
    };
    feature_config::translate_document(&mut map, document_tier);
    normalize_config_for_harness(&mut map, harness);
    if let Some(path) = feature_config::settings_shape::null_path(&map) {
        return Some(format!("invalid_config_null:{path}"));
    }
    let raw = match serde_json::from_value::<RawAftConfig>(Value::Object(map)) {
        Ok(raw) => raw,
        Err(error) => {
            return Some(format!("{} has an invalid setting: {error}", tier.source));
        }
    };
    // A refused name rejects the candidate at either tier, whether or not a
    // project is trusted: a silently dropped variable is exactly the failure
    // mode this list exists to prevent.
    let tier_kind = if tier.tier == "user" {
        crate::bash_env::BashEnvTier::User
    } else {
        crate::bash_env::BashEnvTier::Project
    };
    // The block for the active harness is applied on top of this tier, so it
    // must be as valid as the tier itself. Blocks for other harnesses are
    // never applied here and stay unchecked, as at connect.
    let harness_context = harness.map(|harness| {
        let label = harness.wire_label();
        let block = raw
            .harnesses
            .as_ref()
            .and_then(|blocks| blocks.get(&label))
            .cloned();
        (label, block)
    });
    // A refusal written in the applied harness block is the one to report: it
    // names the block that actually carries the name.
    let harness_refusal = match harness_context.as_ref() {
        Some((label, Some(Value::Object(block)))) => {
            let mut block = block.clone();
            // A nested `harnesses` key is ignored with a warning at connect.
            block.remove("harnesses");
            match serde_json::from_value::<RawAftConfig>(Value::Object(block)) {
                Ok(parsed) => raw_bash_env_refusal(&parsed, tier, tier_kind, Some(label)),
                Err(_) => None,
            }
        }
        _ => None,
    };
    let base_refusal = raw_bash_env_refusal(&raw, tier, tier_kind, None);
    harness_refusal.or(base_refusal)
}

/// The refusal for a `bash.env` name the tier may not set. The message names
/// the key so the author can fix the file: this check runs for every tier and
/// whether or not the project is trusted.
fn refused_bash_env_error(
    tier: &ConfigTier,
    tier_kind: crate::bash_env::BashEnvTier,
    key: &str,
    harness_label: Option<&str>,
) -> String {
    let where_set = match harness_label {
        Some(label) => format!(" in harnesses.{label}"),
        None => String::new(),
    };
    let scope = match tier_kind {
        crate::bash_env::BashEnvTier::User => "cannot be configured",
        crate::bash_env::BashEnvTier::Project => {
            "cannot be configured by a project; set it in user config if you need it"
        }
    };
    format!(
        "{} has blocked bash.env key {key}{where_set}; environment startup hooks, lookup roots, interpreter injectors, Git redirection, AFT controls, sandbox controls and credentials {scope}",
        tier.source
    )
}

/// Refuse a `bash.env` name of the given tier (base block or active harness
/// block). Project values are validated even when the project is untrusted, so
/// a bad commit fails for its author at once rather than on the first machine
/// that trusts it.
fn raw_bash_env_refusal(
    raw: &RawAftConfig,
    tier: &ConfigTier,
    tier_kind: crate::bash_env::BashEnvTier,
    harness_label: Option<&str>,
) -> Option<String> {
    let env = match raw.bash.as_ref() {
        Some(features) => features.env.as_ref(),
        _ => None,
    };
    let found = crate::bash_env::first_refused_env_key(env?, tier_kind);
    let key = found?;
    Some(refused_bash_env_error(tier, tier_kind, key, harness_label))
}

fn parse_config_partially(
    raw_config: Map<String, Value>,
    tier: &ConfigTier,
    warnings: &mut Vec<ConfigWarning>,
) -> RawAftConfig {
    let mut partial = RawAftConfig::default();

    for (key, value) in raw_config {
        let mut one_field = Map::new();
        one_field.insert(key.clone(), value);
        if let Ok(section) = serde_json::from_value::<RawAftConfig>(Value::Object(one_field)) {
            merge_trusted_config(&mut partial, section);
        } else {
            warnings.push(ConfigWarning {
                code: "invalid_config_section",
                key: "config",
                tier: tier.tier.clone(),
                value: "[discarded]".into(),
                message: format!("Discarded invalid configuration section: {key}"),
            });
        }
    }

    partial
}

/// Apply one tier's harness block on top of its base and return the refusal
/// for a `bash.env` name the tier may not set in that block.
///
/// The block is checked before the project trust boundary strips its map: a
/// refused name must reject the candidate at the tier it was written at, and a
/// project harness block must not borrow the user tier's strength.
fn apply_harness_override(
    raw: &mut RawAftConfig,
    harness: Option<&Harness>,
    tier: &ConfigTier,
    trusted: bool,
    tier_kind: crate::bash_env::BashEnvTier,
    warnings: &mut Vec<ConfigWarning>,
    dropped: &mut Vec<DroppedKey>,
) -> Option<String> {
    let Some(overrides) = raw.harnesses.take() else {
        return None;
    };
    let Some(harness) = harness else {
        return None;
    };
    let key = harness.wire_label();
    let Some(value) = overrides.get(&key) else {
        return None;
    };
    let Value::Object(mut override_map) = value.clone() else {
        warnings.push(ConfigWarning {
            code: "invalid_harness_override",
            key: "harnesses",
            tier: tier.tier.clone(),
            value: key,
            message: "Ignoring non-object harness override; overrides must be config objects"
                .to_string(),
        });
        return None;
    };

    if override_map.remove("harnesses").is_some() {
        warnings.push(ConfigWarning {
            code: "nested_harnesses_ignored",
            key: "harnesses",
            tier: tier.tier.clone(),
            value: key.clone(),
            message: format!(
                "Ignoring nested harnesses in harnesses.{key}; harness overrides cannot recurse"
            ),
        });
    }

    normalize_config_for_harness(&mut override_map, Some(harness));

    // The block is refused at the tier it was written at, whether or not the
    // project is trusted, and before the trust boundary below strips the map.
    let refusal = serde_json::from_value::<RawAftConfig>(Value::Object(override_map.clone()))
        .ok()
        .and_then(|parsed| raw_bash_env_refusal(&parsed, tier, tier_kind, Some(&key)));

    match serde_json::from_value::<RawAftConfig>(Value::Object(override_map)) {
        Ok(mut override_config) => {
            if override_config
                .secrets
                .take()
                .and_then(|secrets| secrets.local)
                .is_some_and(|local| local.enabled.is_some())
            {
                push_drop(
                    dropped,
                    feature_config::LOCAL_SECRET_ENABLED_PATH,
                    &tier.tier,
                    "local secret policy is process-wide; only the user-tier base may set it",
                );
            }
            if override_config
                .dev
                .take()
                .is_some_and(|dev| dev.text_overrides.is_some())
            {
                push_drop(
                    dropped,
                    "dev.text_overrides",
                    &tier.tier,
                    "catalog overrides are process-wide; only the user-tier base may set them",
                );
            }
            if override_config
                .durability
                .take()
                .is_some_and(|durability| durability.macos_full_sync.is_some())
            {
                push_drop(
                    dropped,
                    "durability.macos_full_sync",
                    &tier.tier,
                    "sync policy is process-wide; only the user-tier base may set it",
                );
            }
            if override_config
                .storage
                .take()
                .is_some_and(|storage| storage.cache_dir.is_some())
            {
                push_drop(
                    dropped,
                    "storage.cache_dir",
                    &tier.tier,
                    "cache location is storage-wide; only the user-tier base may set it",
                );
            }
            if !trusted
                && override_config
                    .file_access
                    .take()
                    .is_some_and(|access| access.outside_project.is_some())
            {
                push_drop(
                    dropped,
                    "file_access.outside_project",
                    &tier.tier,
                    USER_ONLY_REASON,
                );
            }
            if override_config
                .bash
                .as_mut()
                .and_then(|bash| bash.project_filters.take())
                .is_some()
            {
                push_drop(
                    dropped,
                    "bash.project_filters",
                    &tier.tier,
                    if trusted {
                        TOP_LEVEL_ONLY_REASON
                    } else {
                        USER_ONLY_REASON
                    },
                );
            }
            if override_config
                .sandbox
                .as_mut()
                .and_then(|sandbox| sandbox.escape.take())
                .is_some()
            {
                push_drop(
                    dropped,
                    "sandbox.escape",
                    &tier.tier,
                    if trusted {
                        TOP_LEVEL_ONLY_REASON
                    } else {
                        USER_ONLY_REASON
                    },
                );
            }
            if override_config
                .sandbox
                .as_mut()
                .and_then(|sandbox| sandbox.worker_escape_route.take())
                .is_some()
            {
                push_drop(
                    dropped,
                    "sandbox.worker_escape_route",
                    &tier.tier,
                    if trusted {
                        TOP_LEVEL_ONLY_REASON
                    } else {
                        USER_ONLY_REASON
                    },
                );
            }
            // A project harness block, like the project base, may only turn an
            // index off; a user harness block overrides the user base.
            let override_indexes = override_config.indexes.take();
            if !trusted && override_config.documents.as_ref().and_then(|d| d.scans) == Some(true) {
                override_config.documents = None;
            }
            // Refuse bad nixfmt pairs inside the block before it folds into
            // this file's map, so the block's other formatter entries (and
            // the rest of the block) survive and the warning names where the
            // pair was actually written.
            let block_had_formatter_entries = override_config
                .formatter
                .as_ref()
                .is_some_and(|formatter| !formatter.is_empty());
            sanitize_formatter_map(
                &mut override_config,
                &format!("harnesses.{key}.formatter"),
                &tier.tier,
                warnings,
            );
            // A block whose formatter map was emptied only by refusals said
            // "override these entries", not "clear the file's formatters":
            // fold it as absent so the file's own map survives. An explicitly
            // empty {} still replaces, as written.
            if block_had_formatter_entries
                && override_config
                    .formatter
                    .as_ref()
                    .is_some_and(HashMap::is_empty)
            {
                override_config.formatter = None;
            }
            merge_trusted_config(raw, override_config);
            raw.indexes = merge_indexes(raw.indexes, override_indexes, !trusted);
        }
        Err(_) => warnings.push(ConfigWarning {
            code: "invalid_harness_override",
            key: "harnesses",
            tier: tier.tier.clone(),
            value: key,
            message: "Ignoring invalid harness override; it must use the root config shape"
                .to_string(),
        }),
    }
    refusal
}

fn merge_trusted_config(base: &mut RawAftConfig, override_config: RawAftConfig) {
    if let Some(text_overrides) = override_config.dev.and_then(|dev| dev.text_overrides) {
        base.dev.get_or_insert_with(RawDev::default).text_overrides = Some(text_overrides);
    }
    if override_config.shell.is_some() {
        base.shell = override_config.shell.clone();
    }
    if let Some(enabled) = override_config
        .secrets
        .and_then(|secrets| secrets.local)
        .and_then(|local| local.enabled)
    {
        base.secrets = Some(RawSecrets {
            local: Some(RawLocalSecrets {
                enabled: Some(enabled),
            }),
        });
    }
    if let Some(value) = override_config
        .durability
        .and_then(|durability| durability.macos_full_sync)
    {
        base.durability
            .get_or_insert_with(RawDurability::default)
            .macos_full_sync = Some(value);
    }
    if let Some(choice) = override_config
        .storage
        .and_then(|storage| storage.cache_dir)
    {
        merge_cache_dir(
            &mut base
                .storage
                .get_or_insert_with(RawStorage::default)
                .cache_dir,
            choice,
        );
    }
    if override_config.harnesses.is_some() {
        base.harnesses = override_config.harnesses.clone();
    }
    if override_config.schema.is_some() {
        base.schema = override_config.schema;
    }
    if override_config.edit_mode.is_some() {
        base.edit_mode = override_config.edit_mode;
    }
    if override_config.format_on_edit.is_some() {
        base.format_on_edit = override_config.format_on_edit;
    }
    if let Some(scans) = override_config
        .documents
        .and_then(|documents| documents.scans)
    {
        base.documents = Some(RawDocuments { scans: Some(scans) });
    }
    if override_config.revision_reads.is_some() {
        base.revision_reads = override_config.revision_reads;
    }
    if override_config.formatter_timeout_secs.is_some() {
        base.formatter_timeout_secs = override_config.formatter_timeout_secs;
    }
    if override_config.type_checker_timeout_secs.is_some() {
        base.type_checker_timeout_secs = override_config.type_checker_timeout_secs;
    }
    if override_config.validate_on_edit.is_some() {
        base.validate_on_edit = override_config.validate_on_edit;
    }
    if override_config.formatter.is_some() {
        base.formatter = override_config.formatter;
    }
    if override_config.checker.is_some() {
        base.checker = override_config.checker;
    }
    if override_config.configure_warnings_delivery.is_some() {
        base.configure_warnings_delivery = override_config.configure_warnings_delivery;
    }
    // Disables only accumulate: a harness block adds to its base list and can
    // never re-enable a base disable.
    union_disabled_tools(&mut base.disabled_tools, override_config.disabled_tools);
    if let Some(value) = override_config
        .file_access
        .and_then(|access| access.outside_project)
    {
        base.file_access
            .get_or_insert_with(RawFileAccess::default)
            .outside_project = Some(value);
    }
    base.indexes = merge_indexes(base.indexes, override_config.indexes, false);
    if override_config.index.is_some() {
        base.index = override_config.index;
    }
    if override_config.memory.is_some() {
        base.memory = override_config.memory;
    }
    if override_config.inspect.is_some() {
        base.inspect = override_config.inspect;
    }
    if override_config.idle.is_some() {
        // Per key, so a harness block that sets one idle window keeps the
        // other window from the file's base block.
        base.idle = merge_idle_config(base.idle.take(), override_config.idle);
    }
    if override_config.backup.is_some() {
        base.backup = override_config.backup;
    }
    if let Some(mut github) = override_config.github {
        // The block replaces the base block, but an explicit setting there must
        // not turn into "not set", which is a state of its own.
        github.shim = github
            .shim
            .or_else(|| base.github.as_ref().and_then(|base| base.shim));
        base.github = Some(github);
    }
    if override_config.gh_shim.is_some() {
        base.gh_shim = override_config.gh_shim;
    }
    if override_config.git.is_some() {
        base.git = override_config.git;
    }
    if override_config.pi.is_some() {
        base.pi = override_config.pi;
    }
    if let Some(next) = override_config.sandbox {
        let sandbox = base.sandbox.get_or_insert_with(RawSandbox::default);
        if let Some(next) = next.profile {
            let profile = sandbox.profile.get_or_insert_with(RawSandboxRoles::default);
            if next.worker.is_some() {
                profile.worker = next.worker;
            }
            if next.head.is_some() {
                profile.head = next.head;
            }
        }
        if next.write_allow.is_some() {
            sandbox.write_allow = next.write_allow;
        }
        if next.write_deny.is_some() {
            sandbox.write_deny = next.write_deny;
        }
        if next.read_deny.is_some() {
            sandbox.read_deny = next.read_deny;
        }
    }
    if override_config.bash.is_some() {
        // A harness block merges its `bash.env` names into the base block
        // instead of replacing it, so adding one name under
        // `harnesses.<name>` cannot silently drop every base name. A project
        // harness block is only looked at after this tier's own trust boundary,
        // so a strength reserved for the user tier cannot be borrowed through
        // `harnesses`. A name the boundary strips is still refused by
        // `raw_bash_env_refusal` before this merge.
        base.bash = merge_bash_config(base.bash.take(), override_config.bash);
    }
    if override_config.experimental.is_some() {
        base.experimental = override_config.experimental;
    }
    if override_config.lsp.is_some() {
        base.lsp = override_config.lsp;
    }
    if override_config.url_fetch_allow_private.is_some() {
        base.url_fetch_allow_private = override_config.url_fetch_allow_private;
    }
    if override_config.semantic.is_some() {
        base.semantic = override_config.semantic;
    }
    if override_config.search.is_some() {
        base.search = override_config.search;
    }
    if override_config.auto_update.is_some() {
        base.auto_update = override_config.auto_update;
    }
    if override_config.bridge.is_some() {
        base.bridge = override_config.bridge;
    }
    if override_config.subc.is_some() {
        base.subc = override_config.subc;
    }

    if let Some(remote_exec) = override_config.remote_exec {
        let merged = base.remote_exec.get_or_insert_with(RawRemoteExec::default);
        if remote_exec.enabled.is_some() {
            merged.enabled = remote_exec.enabled;
        }
        if remote_exec.default_demand.is_some() {
            merged.default_demand = remote_exec.default_demand;
        }
    }
}

fn merge_project_config(base: &mut RawAftConfig, project: RawAftConfig) {
    // Project-safe shallow top-level fields.
    if project.edit_mode.is_some() {
        base.edit_mode = project.edit_mode;
    }
    if project.format_on_edit.is_some() {
        base.format_on_edit = project.format_on_edit;
    }
    // Reading git objects of the session's own repository grants nothing the
    // read permission rules do not already allow, so a project may opt in.
    if project.revision_reads.is_some() {
        base.revision_reads = project.revision_reads;
    }
    if project.validate_on_edit.is_some() {
        base.validate_on_edit = project.validate_on_edit;
    }
    if project.configure_warnings_delivery.is_some() {
        base.configure_warnings_delivery = project.configure_warnings_delivery;
    }
    // A project may switch an index off but never back on.
    base.indexes = merge_indexes(base.indexes, project.indexes, true);
    // Like index fill, scan recognition can be declined by a project but a
    // project cannot turn it back on for someone who switched it off.
    if project.documents.and_then(|documents| documents.scans) == Some(false) {
        base.documents = Some(RawDocuments { scans: Some(false) });
    }

    merge_formatter_map(&mut base.formatter, project.formatter);
    merge_checker_map(&mut base.checker, project.checker);
    merge_disabled_tools(&mut base.disabled_tools, project.disabled_tools);
    base.semantic = merge_semantic_config(base.semantic.take(), project.semantic);
    base.search = merge_project_search(base.search.take(), project.search);
    base.lsp = merge_lsp_config(base.lsp.take(), project.lsp);
    base.experimental = merge_experimental_config(base.experimental.take(), project.experimental);
    let ceiling = base.bash.as_ref().and_then(|bash| bash.memory_limit_mib);
    let mut project_bash = project_safe_bash(project.bash);
    if let Some(features) = &mut project_bash {
        features.memory_limit_mib = match (ceiling, features.memory_limit_mib) {
            (Some(user), Some(project)) => Some(user.min(project)),
            (_, value) => value,
        };
    }
    base.bash = merge_bash_config(base.bash.take(), project_bash);
    base.inspect = merge_inspect_config(base.inspect.take(), project.inspect);
    base.idle = merge_idle_config(base.idle.take(), project.idle);
    base.backup = merge_project_backup_config(base.backup.take(), project.backup);
    if project.git.is_some() {
        base.git = project.git;
    }
    base.pi = merge_pi_config(base.pi.take(), project.pi);
    base.sandbox = merge_project_sandbox(base.sandbox.take(), project.sandbox);
    // A project may turn remote runs off for itself, never on: running a
    // repository's commands on a shared build server is the user's decision.
    if project
        .remote_exec
        .as_ref()
        .is_some_and(|remote| remote.enabled == Some(false))
    {
        base.remote_exec_project_off = true;
    }
}

/// A project may set `search.rerank.backend` to `"off"` and nothing else;
/// `record_project_drops` reports every other value it supplied.
fn merge_project_search(base: Option<RawSearch>, project: Option<RawSearch>) -> Option<RawSearch> {
    let disables = project
        .and_then(|search| search.rerank)
        .is_some_and(|rerank| rerank.backend == Some(RerankBackendKind::Off));
    if !disables {
        return base;
    }
    let mut search = base.unwrap_or_default();
    search.rerank.get_or_insert_with(RawRerank::default).backend = Some(RerankBackendKind::Off);
    Some(search)
}

/// An all-empty `rerank` object serializes like no block unless a default
/// backend is supplied.
fn resolve_search_config(
    raw: Option<&RawSearch>,
    default_backend: Option<RerankBackendKind>,
) -> SearchConfig {
    let mut rerank = raw
        .and_then(|search| search.rerank.as_ref())
        .map(|rerank| RerankConfig {
            backend: rerank.backend,
            model: rerank.model.clone(),
            endpoint: rerank.endpoint.clone(),
            api_key: rerank.api_key.clone(),
            top_n: rerank.top_n,
            timeout_ms: rerank.timeout_ms,
        })
        .unwrap_or_default();
    rerank.backend = rerank.backend.or(default_backend);
    SearchConfig {
        rerank: (rerank != RerankConfig::default()).then_some(rerank),
    }
}

fn merge_project_backup_config(
    base: Option<RawBackup>,
    project: Option<RawBackup>,
) -> Option<RawBackup> {
    let Some(project_max_file_size) = project.and_then(|backup| backup.max_file_size) else {
        return base;
    };
    let mut backup = base.unwrap_or_default();
    backup.max_file_size = Some(project_max_file_size);
    Some(backup)
}

fn merge_project_sandbox(
    base: Option<RawSandbox>,
    project: Option<RawSandbox>,
) -> Option<RawSandbox> {
    let Some(project) = project else {
        return base;
    };
    let mut sandbox = base.unwrap_or_default();
    sandbox.close_cortexkit_data = project
        .close_cortexkit_data
        .filter(|close| *close)
        .or(sandbox.close_cortexkit_data);
    if let Some(project_denies) = project.read_deny {
        let denies = sandbox.read_deny.get_or_insert_with(Vec::new);
        for path in project_denies {
            if !denies.contains(&path) {
                denies.push(path);
            }
        }
    }
    if let Some(next) = project.profile {
        let floor = resolve_sandbox_config(Some(&sandbox)).profile;
        let profile = sandbox.profile.get_or_insert_with(RawSandboxRoles::default);
        if let Some(worker) = next.worker.filter(|value| *value >= floor.worker) {
            profile.worker = Some(worker);
        }
        if let Some(head) = next.head.filter(|value| *value >= floor.head) {
            profile.head = Some(head);
        }
    }
    // A project may route its workers' escapes to the person; `head` is
    // user-only and was already reported as dropped.
    if project.worker_escape_route == Some(crate::config::SandboxWorkerEscapeRoute::Person) {
        sandbox.worker_escape_route = project.worker_escape_route;
    }
    (sandbox.profile.is_some()
        || sandbox.write_allow.is_some()
        || sandbox.write_deny.is_some()
        || sandbox.read_deny.is_some()
        || sandbox.close_cortexkit_data.is_some()
        || sandbox.escape.is_some()
        || sandbox.programs.is_some()
        || sandbox.worker_escape_route.is_some())
    .then_some(sandbox)
}

/// Formatter map schema: the shared value enum plus a `patternProperties`
/// rule so editors flag `nixfmt` under any language key other than `nix` —
/// the same rule the resolver enforces when the config is read. Pattern keys
/// no longer fall under `additionalProperties` (a matched property is
/// excluded from it), so the pattern entry carries the value schema itself
/// in `allOf`, keeping every key's value check alive; `additionalProperties`
/// still covers the exempt `nix` key.
fn formatter_map_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema =
        <HashMap<String, RawFormatter> as schemars::JsonSchema>::json_schema(generator);
    let value_schema = schema
        .get("additionalProperties")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({ "type": "string" }));
    // A pattern-matched key is excluded from additionalProperties, so the
    // pattern entry carries the full value schema plus the pair refusal;
    // additionalProperties (kept) still checks the sole unmatched key, `nix`.
    // [\s\S] (not `.`) so keys containing line breaks — which the loaders
    // refuse as unknown languages — are flagged too. The end-of-input check
    // is `(?![\s\S])`, not `$`, so engines that let `$` match before a final
    // line terminator still flag `nix\n`, while `nix` itself stays outside
    // the pattern.
    schema.insert(
        "patternProperties".to_string(),
        serde_json::json!({
            "^(?!nix(?![\\s\\S]))[\\s\\S]*$": { "allOf": [value_schema, { "not": { "const": "nixfmt" } }] }
        }),
    );
    schema
}

/// Drops `formatter.<language> = "nixfmt"` pairs where the key is not `nix`,
/// per config file (and per harness block, before it folds into the file's
/// map) and before files merge, warning once per dropped pair. The other
/// entries of the map survive, and a lower-precedence file's value for the
/// same language is not erased by a post-merge removal. `source` names where
/// the pair was written (top-level `formatter` or `harnesses.<name>.formatter`).
fn sanitize_formatter_map(
    raw: &mut RawAftConfig,
    source: &str,
    tier: &str,
    warnings: &mut Vec<ConfigWarning>,
) {
    let Some(formatter) = raw.formatter.as_mut() else {
        return;
    };
    for (language, tool) in formatter.clone() {
        if tool != RawFormatter::Nixfmt || language == "nix" {
            continue;
        }
        formatter.remove(&language);
        warnings.push(ConfigWarning {
            code: "nixfmt_wrong_language",
            key: "formatter",
            tier: tier.to_string(),
            value: format!("{language}=nixfmt"),
            message: format!(
                "nixfmt formats Nix files only; {source}.{language} = \"nixfmt\" is dropped and {language} keeps its configured formatter or detection"
            ),
        });
    }
}

fn merge_formatter_map(
    base: &mut Option<HashMap<String, RawFormatter>>,
    override_map: Option<HashMap<String, RawFormatter>>,
) {
    let Some(override_map) = override_map else {
        return;
    };
    if override_map.is_empty() && base.as_ref().is_none_or(HashMap::is_empty) {
        return;
    }
    let target = base.get_or_insert_with(HashMap::new);
    target.extend(override_map);
}

fn merge_checker_map(
    base: &mut Option<HashMap<String, RawChecker>>,
    override_map: Option<HashMap<String, RawChecker>>,
) {
    let Some(override_map) = override_map else {
        return;
    };
    if override_map.is_empty() && base.as_ref().is_none_or(HashMap::is_empty) {
        return;
    }
    let target = base.get_or_insert_with(HashMap::new);
    target.extend(override_map);
}

fn merge_disabled_tools(base: &mut Option<Vec<String>>, override_tools: Option<Vec<String>>) {
    // Project disables of protected slots (aft_safety and the seven host tool
    // names) are ignored; `record_project_drops` reports them.
    union_disabled_tools(
        base,
        override_tools.map(|tools| {
            tools
                .into_iter()
                .filter(|tool| !feature_config::is_project_protected_tool(tool))
                .collect()
        }),
    );
}

/// Union two raw disabled lists, preserving presence: an explicit empty list
/// on either side yields an explicit (possibly empty) result.
fn union_disabled_tools(base: &mut Option<Vec<String>>, override_tools: Option<Vec<String>>) {
    let Some(override_tools) = override_tools else {
        return;
    };
    let mut merged = base.take().unwrap_or_default();
    merged.extend(override_tools);
    *base = Some(feature_config::normalize_tool_list(merged));
}

/// Merge index switches. Trusted overrides replace each supplied leaf;
/// restricted (project) overrides can only turn a leaf off.
fn merge_indexes(
    base: Option<RawIndexes>,
    override_indexes: Option<RawIndexes>,
    restricted: bool,
) -> Option<RawIndexes> {
    let Some(override_indexes) = override_indexes else {
        return base;
    };
    let mut merged = base.unwrap_or_default();
    let apply = |slot: &mut Option<bool>, value: Option<bool>| match value {
        Some(false) => *slot = Some(false),
        Some(true) if !restricted => *slot = Some(true),
        _ => {}
    };
    apply(&mut merged.trigram, override_indexes.trigram);
    apply(&mut merged.semantic, override_indexes.semantic);
    apply(&mut merged.callgraph, override_indexes.callgraph);
    Some(merged)
}

fn merge_semantic_config(
    base: Option<RawSemantic>,
    override_semantic: Option<RawSemantic>,
) -> Option<RawSemantic> {
    let mut semantic = base.unwrap_or(RawSemantic {
        backend: None,
        documents: None,
        model: None,
        base_url: None,
        api_key: None,
        timeout_ms: None,
        query_timeout_ms: None,
        query_instruction: None,
        max_batch_size: None,
        max_input_tokens: None,
        max_files: None,
    });

    if let Some(project) = override_semantic {
        if let Some(documents) = project.documents {
            semantic.documents = Some(documents.min(semantic.documents.unwrap_or_default()));
        }
        if project.model.is_some() {
            semantic.model = project.model;
        }
        if project.timeout_ms.is_some() {
            semantic.timeout_ms = project.timeout_ms;
        }
        if project.query_instruction.is_some() {
            semantic.query_instruction = project.query_instruction;
        }
        if project.max_batch_size.is_some() {
            semantic.max_batch_size = project.max_batch_size;
        }
        if project.max_input_tokens.is_some() {
            semantic.max_input_tokens = project.max_input_tokens;
        }
        if project.max_files.is_some() {
            semantic.max_files = project.max_files;
        }
    }

    (!semantic.is_empty()).then_some(semantic)
}

fn worker_rust_analyzer_limit(lsp: Option<&RawLsp>) -> usize {
    lsp.and_then(|lsp| lsp.worker_rust_analyzers)
        .unwrap_or(crate::config::DEFAULT_WORKER_RUST_ANALYZERS)
}

fn merge_lsp_config(base: Option<RawLsp>, override_lsp: Option<RawLsp>) -> Option<RawLsp> {
    let mut lsp = base.unwrap_or_default();

    if let Some(project) = override_lsp {
        if let Some(max_servers) = project.max_servers {
            if max_servers <= lsp.max_servers.unwrap_or(8) {
                lsp.max_servers = Some(max_servers);
            }
        }
        if let Some(limit) = project.worker_rust_analyzers {
            if limit <= worker_rust_analyzer_limit(Some(&lsp)) {
                lsp.worker_rust_analyzers = Some(limit);
            }
        }
        if let Some(idle) = project.idle_minutes {
            if lsp_idle_minutes(Some(idle)) <= lsp_idle_minutes(lsp.idle_minutes) {
                lsp.idle_minutes = Some(idle);
            }
        }
        if project.idle_shutdown == Some(true) {
            lsp.idle_shutdown = Some(true);
        }
        if project.python.is_some() {
            lsp.python = project.python;
        }
        if project.diagnostics_on_edit.is_some() {
            lsp.diagnostics_on_edit = project.diagnostics_on_edit;
        }
    }

    (!lsp.is_empty()).then_some(lsp)
}

fn merge_experimental_config(
    base: Option<RawExperimental>,
    override_experimental: Option<RawExperimental>,
) -> Option<RawExperimental> {
    let Some(override_experimental) = override_experimental else {
        return base;
    };

    let mut experimental = base.unwrap_or_default();
    experimental.lsp_ty = override_experimental.lsp_ty.or(experimental.lsp_ty);

    (!experimental.is_empty()).then_some(experimental)
}

fn project_safe_bash(project: Option<RawBashFeatures>) -> Option<RawBashFeatures> {
    project.map(|mut features| {
        features.project_filters = None;
        features.changed_files = features
            .changed_files
            .filter(|mode| *mode == crate::config::BashChangedFiles::Off);
        features.match_unreadable_text = None;
        features.priority = None;
        features.linux_scope = None;
        features.linux_scope_max_runtime_secs = None;
        // Project environment entries retain their own tier through resolution.
        features.project_env = features.env.take();
        features.project_filter_settings = features.filters.take();
        features.runon_env = None;
        features.disclaim_privacy = features.disclaim_privacy.filter(|value| *value);
        features
    })
}

#[cfg(any(test, feature = "test-support"))]
#[test]
fn retired_runon_gate_preserves_explicit_user_choice_and_project_cannot_change_it() {
    assert!(!resolve_config(&[]).config.remote_exec.enabled);
    for (legacy, expected) in [(Some(false), false), (Some(true), true), (None, true)] {
        let mut user = serde_json::json!({"remote_exec":{"enabled":true}});
        if let Some(legacy) = legacy {
            user["bash"] = serde_json::json!({"runon_enabled":legacy});
        }
        let result = resolve_config(&[
            ConfigTier {
                tier: "user".into(),
                source: "user.jsonc".into(),
                doc: user.to_string(),
            },
            ConfigTier {
                tier: "project".into(),
                source: "project.jsonc".into(),
                doc: r#"{"bash":{"runon_enabled":false}}"#.into(),
            },
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.remote_exec.enabled, expected);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[test]
fn macos_full_sync_is_user_only_and_defaults_off() {
    let defaults = resolve_config(&[]);
    assert!(!defaults.config.durability.macos_full_sync);
    assert!(!Config::default().durability.macos_full_sync);
    for enabled in [false, true] {
        let result = resolve_config(&[
            ConfigTier {
                tier: "user".into(),
                source: "user.jsonc".into(),
                doc: format!("{{\"durability\":{{\"macos_full_sync\":{enabled}}}}}"),
            },
            ConfigTier {
                tier: "project".into(),
                source: "project.jsonc".into(),
                doc: format!("{{\"durability\":{{\"macos_full_sync\":{}}}}}", !enabled),
            },
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.durability.macos_full_sync, enabled);
        assert!(result
            .dropped
            .iter()
            .any(|drop| { drop.key == "durability.macos_full_sync" && drop.tier == "project" }));
    }
    let project = resolve_config(&[ConfigTier {
        tier: "project".into(),
        source: "project.jsonc".into(),
        doc: r#"{"durability":{"macos_full_sync":true}}"#.into(),
    }]);
    assert!(!project.config.durability.macos_full_sync);
    assert_eq!(project.dropped[0].key, "durability.macos_full_sync");
}

#[cfg(test)]
#[test]
fn macos_full_sync_ignores_all_harness_overrides() {
    for harness in [Harness::Opencode, Harness::Pi] {
        for base in [false, true] {
            let key = harness.wire_label();
            let result = resolve_config_for_harness(
                &[
                    ConfigTier {
                        tier: "user".into(),
                        source: "user.jsonc".into(),
                        doc: serde_json::json!({
                            "durability": {"macos_full_sync": base},
                            "harnesses": {(key.clone()): {"durability": {"macos_full_sync": !base}}}
                        })
                        .to_string(),
                    },
                    ConfigTier {
                        tier: "project".into(),
                        source: "project.jsonc".into(),
                        doc: serde_json::json!({
                            "harnesses": {(key.clone()): {"durability": {"macos_full_sync": !base}}}
                        })
                        .to_string(),
                    },
                ],
                Some(&harness),
            );
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.config.durability.macos_full_sync, base);
            for tier in ["user", "project"] {
                assert!(result
                    .dropped
                    .iter()
                    .any(|drop| { drop.key == "durability.macos_full_sync" && drop.tier == tier }));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn bash_memory_limit_parses_and_project_cannot_raise_it() {
    let resolve = |user: &str, project: &str| {
        serde_json::to_value(
            resolve_config(&[
                ConfigTier {
                    tier: "user".into(),
                    source: "user.jsonc".into(),
                    doc: user.into(),
                },
                ConfigTier {
                    tier: "project".into(),
                    source: "project.jsonc".into(),
                    doc: project.into(),
                },
            ])
            .config
            .bash,
        )
        .unwrap()["memory_limit_mib"]
            .clone()
    };
    assert_eq!(
        resolve(r#"{"bash":{"memory_limit_mib":64}}"#, "{}"),
        serde_json::json!(64)
    );
    assert_eq!(
        resolve(
            r#"{"bash":{"memory_limit_mib":64}}"#,
            r#"{"bash":{"memory_limit_mib":128}}"#
        ),
        serde_json::json!(64)
    );
    assert_eq!(
        resolve(
            r#"{"bash":{"memory_limit_mib":64}}"#,
            r#"{"bash":{"memory_limit_mib":32}}"#
        ),
        serde_json::json!(32)
    );
    assert_eq!(
        resolve(r#"{"bash":{"memory_limit_mib":64}}"#, r#"{"bash":false}"#),
        serde_json::json!(64)
    );
}

#[cfg(any(test, feature = "test-support"))]
#[test]
fn bash_memory_limit_rejects_invalid_values() {
    assert!(resolve_config(&[]).config.bash.memory_limit_mib.is_none());
    for value in ["0", "-1", "1.5", "true", "\"4GB\"", "4294967296"] {
        let doc = format!("{{\"bash\":{{\"memory_limit_mib\":{value}}}}}");
        assert!(serde_json::from_str::<RawAftConfig>(&doc).is_err(), "{doc}");
    }
}

fn merge_bash_config(
    base: Option<RawBashFeatures>,
    override_bash: Option<RawBashFeatures>,
) -> Option<RawBashFeatures> {
    match (base, override_bash) {
        (None, None) => None,
        (None, Some(override_bash)) => Some(override_bash),
        (Some(base), None) => Some(base),
        (Some(base), Some(override_bash)) => {
            let override_features = override_bash;
            Some(RawBashFeatures {
                changed_files: override_features.changed_files.or(base.changed_files),
                enabled: override_features.enabled.or(base.enabled),
                rewrite: override_features.rewrite.or(base.rewrite),
                compress: override_features.compress.or(base.compress),
                project_filters: override_features.project_filters.or(base.project_filters),
                background: override_features.background.or(base.background),
                host_fallback: override_features.host_fallback.or(base.host_fallback),
                subagent_background: override_features
                    .subagent_background
                    .or(base.subagent_background),
                detach_on_user_message: override_features
                    .detach_on_user_message
                    .or(base.detach_on_user_message),
                match_unreadable_text: override_features
                    .match_unreadable_text
                    .or(base.match_unreadable_text),
                db_schema_hints: override_features.db_schema_hints.or(base.db_schema_hints),
                long_running_reminder_enabled: override_features
                    .long_running_reminder_enabled
                    .or(base.long_running_reminder_enabled),
                long_running_reminder_interval_ms: override_features
                    .long_running_reminder_interval_ms
                    .or(base.long_running_reminder_interval_ms),
                foreground_wait_window_ms: override_features
                    .foreground_wait_window_ms
                    .or(base.foreground_wait_window_ms),
                watch_sync_max_ms: override_features
                    .watch_sync_max_ms
                    .or(base.watch_sync_max_ms),
                worker_wait_max_ms: override_features
                    .worker_wait_max_ms
                    .or(base.worker_wait_max_ms),
                priority: override_features.priority.or(base.priority),
                linux_scope: override_features.linux_scope.or(base.linux_scope),
                linux_scope_max_runtime_secs: override_features
                    .linux_scope_max_runtime_secs
                    .or(base.linux_scope_max_runtime_secs),
                memory_limit_mib: override_features.memory_limit_mib.or(base.memory_limit_mib),
                disclaim_privacy: override_features.disclaim_privacy.or(base.disclaim_privacy),
                powershell_tool: override_features.powershell_tool.or(base.powershell_tool),
                env: merge_env_maps(base.env, override_features.env),
                project_env: merge_env_maps(base.project_env, override_features.project_env),
                filters: merge_env_maps(base.filters, override_features.filters),
                project_filter_settings: merge_env_maps(
                    base.project_filter_settings,
                    override_features.project_filter_settings,
                ),
                runon_env: override_features.runon_env.or(base.runon_env),
            })
        }
    }
}

/// Merge two `bash.env` maps by name: the override adds or replaces single
/// names and never removes a base name.
fn merge_env_maps<T>(
    base: Option<BTreeMap<String, T>>,
    override_map: Option<BTreeMap<String, T>>,
) -> Option<BTreeMap<String, T>> {
    match (base, override_map) {
        (None, None) => None,
        (Some(base), None) => Some(base),
        (None, Some(override_map)) => Some(override_map),
        (Some(mut base), Some(override_map)) => {
            base.extend(override_map);
            Some(base)
        }
    }
}

fn merge_idle_config(base: Option<RawIdle>, override_idle: Option<RawIdle>) -> Option<RawIdle> {
    let Some(override_idle) = override_idle else {
        return base;
    };
    let mut idle = base.unwrap_or_default();
    if override_idle.root_ttl_minutes.is_some() {
        idle.root_ttl_minutes = override_idle.root_ttl_minutes;
    }
    if override_idle.checkout_hours.is_some() {
        idle.checkout_hours = override_idle.checkout_hours;
    }
    (!idle.is_empty()).then_some(idle)
}

fn merge_inspect_config(
    base: Option<RawInspect>,
    override_inspect: Option<RawInspect>,
) -> Option<RawInspect> {
    let Some(override_inspect) = override_inspect else {
        return base;
    };

    let mut inspect = base.unwrap_or_default();
    inspect.enabled = override_inspect.enabled.or(inspect.enabled);
    if let Some(project_timeout) = override_inspect.diagnostics_timeout_ms {
        // A project may ask for more time, but it must not silently shrink another
        // consumer's diagnostic completeness by reducing the user's effective wait.
        inspect.diagnostics_timeout_ms = Some(
            project_timeout.max(
                inspect
                    .diagnostics_timeout_ms
                    .unwrap_or(DEFAULT_INSPECT_DIAGNOSTICS_TIMEOUT_MS),
            ),
        );
    }
    inspect.tier2_pass_timeout_ms = override_inspect
        .tier2_pass_timeout_ms
        .or(inspect.tier2_pass_timeout_ms);
    if let Some(project) = override_inspect.categories {
        let categories = inspect.categories.get_or_insert_with(BTreeMap::new);
        for (key, enabled) in project {
            let user_enabled = categories.get(&key).copied().unwrap_or(true);
            categories.insert(key, enabled && user_enabled);
        }
    }
    inspect.duplicates = merge_inspect_duplicates(inspect.duplicates, override_inspect.duplicates);

    (!inspect.is_empty()).then_some(inspect)
}

/// Merge a project tier's `pi` block. `external_access_ask: false` is ignored
/// there: a repository must not silence a protection the user has, so a
/// project may only turn the outside-access prompt on. `record_project_drops`
/// reports the ignored value.
fn merge_pi_config(base: Option<RawPi>, override_pi: Option<RawPi>) -> Option<RawPi> {
    let Some(override_pi) = override_pi else {
        return base;
    };

    let mut pi = base.unwrap_or_default();
    pi.tool_presentation = override_pi.tool_presentation.or(pi.tool_presentation);
    pi.external_access_ask = override_pi
        .external_access_ask
        .filter(|ask| *ask)
        .or(pi.external_access_ask);
    (!pi.is_empty()).then_some(pi)
}

fn merge_inspect_duplicates(
    base: Option<RawInspectDuplicates>,
    override_duplicates: Option<RawInspectDuplicates>,
) -> Option<RawInspectDuplicates> {
    let Some(override_duplicates) = override_duplicates else {
        return base;
    };

    let mut duplicates = base.unwrap_or_default();
    duplicates.expected_mirrors = override_duplicates
        .expected_mirrors
        .or(duplicates.expected_mirrors);

    (!duplicates.is_empty()).then_some(duplicates)
}

/// Resource settings are ordered by cost: a shorter idle window or an off
/// category tightens the user's budget. A project cannot increase that budget.
fn record_resource_loosening(
    base: &RawAftConfig,
    project: &RawAftConfig,
    tier: &str,
    dropped: &mut Vec<DroppedKey>,
) {
    if base.sandbox.as_ref().and_then(|s| s.close_cortexkit_data) == Some(true)
        && project
            .sandbox
            .as_ref()
            .and_then(|s| s.close_cortexkit_data)
            == Some(false)
    {
        push_drop(
            dropped,
            "sandbox.close_cortexkit_data",
            tier,
            "projects may only close the CortexKit data folder to file tools",
        );
    }
    let floor = resolve_sandbox_config(base.sandbox.as_ref()).profile;
    if let Some(profile) = project
        .sandbox
        .as_ref()
        .and_then(|sandbox| sandbox.profile.as_ref())
    {
        for (role, next, floor) in [
            ("worker", profile.worker, floor.worker),
            ("head", profile.head, floor.head),
        ] {
            if next.is_some_and(|next| next < floor) {
                push_drop(
                    dropped,
                    &format!("sandbox.profile.{role}"),
                    tier,
                    "projects may only select a stricter sandbox profile",
                );
            }
        }
    }
    const REASON: &str = "resource: project settings may only tighten the user budget";
    if let Some(next) = project.lsp.as_ref().and_then(|lsp| lsp.max_servers) {
        let floor = base
            .lsp
            .as_ref()
            .and_then(|lsp| lsp.max_servers)
            .unwrap_or(8);
        if next > floor {
            push_drop(dropped, "lsp.max_servers", tier, REASON);
        }
    }
    if project
        .lsp
        .as_ref()
        .and_then(|lsp| lsp.worker_rust_analyzers)
        .is_some_and(|next| next > worker_rust_analyzer_limit(base.lsp.as_ref()))
    {
        push_drop(dropped, "lsp.worker_rust_analyzers", tier, REASON);
    }
    let cap = |raw: &RawAftConfig| raw.bash.as_ref().and_then(|bash| bash.memory_limit_mib);
    if let (Some(user), Some(project)) = (cap(base), cap(project)) {
        if project > user {
            push_drop(dropped, "bash.memory_limit_mib", tier, REASON);
        }
    }
    if let Some(next) = project.lsp.as_ref().and_then(|lsp| lsp.idle_minutes) {
        let floor = base.lsp.as_ref().and_then(|lsp| lsp.idle_minutes);
        if lsp_idle_minutes(Some(next)) > lsp_idle_minutes(floor) {
            push_drop(dropped, "lsp.idle_minutes", tier, REASON);
        }
    }
    if project.lsp.as_ref().and_then(|lsp| lsp.idle_shutdown) == Some(false)
        && base.lsp.as_ref().and_then(|lsp| lsp.idle_shutdown) != Some(false)
    {
        push_drop(dropped, "lsp.idle_shutdown", tier, REASON);
    }
    if let Some(categories) = project
        .inspect
        .as_ref()
        .and_then(|inspect| inspect.categories.as_ref())
    {
        for (key, enabled) in categories {
            let floor = base
                .inspect
                .as_ref()
                .and_then(|inspect| inspect.categories.as_ref())
                .and_then(|categories| categories.get(key))
                .copied()
                .unwrap_or(true);
            if *enabled && !floor {
                push_drop(dropped, &format!("inspect.categories.{key}"), tier, REASON);
            }
        }
    }
}

fn record_project_drops(raw: &RawAftConfig, tier: &str, dropped: &mut Vec<DroppedKey>) {
    if raw
        .dev
        .as_ref()
        .is_some_and(|dev| dev.text_overrides.is_some())
    {
        push_drop(dropped, "dev.text_overrides", tier, USER_ONLY_REASON);
    }
    if raw
        .shell
        .as_ref()
        .is_some_and(|shell| shell.env_provider.is_some())
    {
        push_drop(dropped, "shell.env_provider", tier, USER_ONLY_REASON);
    }
    if raw
        .secrets
        .as_ref()
        .and_then(|secrets| secrets.local.as_ref())
        .is_some_and(|local| local.enabled.is_some())
    {
        push_drop(
            dropped,
            feature_config::LOCAL_SECRET_ENABLED_PATH,
            tier,
            USER_ONLY_REASON,
        );
    }
    if raw
        .durability
        .as_ref()
        .is_some_and(|durability| durability.macos_full_sync.is_some())
    {
        push_drop(
            dropped,
            "durability.macos_full_sync",
            tier,
            USER_ONLY_REASON,
        );
    }
    if raw
        .storage
        .as_ref()
        .is_some_and(|storage| storage.cache_dir.is_some())
    {
        push_drop(dropped, "storage.cache_dir", tier, USER_ONLY_REASON);
    }
    if matches!(&raw.bash, Some(features) if features.disclaim_privacy == Some(false)) {
        push_drop(
            dropped,
            "bash.disclaim_privacy",
            tier,
            "projects may only enable privacy disclaiming",
        );
    }
    // A project's own `bash.env` is not dropped: it is validated and carried in
    // `project_env`, then applied only while the project is trusted.
    if matches!(&raw.bash, Some(features) if features.runon_env.is_some()) {
        push_drop(dropped, "bash.runon_env", tier, USER_ONLY_REASON);
    }
    if matches!(&raw.bash, Some(features) if features.project_filters.is_some()) {
        push_drop(dropped, "bash.project_filters", tier, USER_ONLY_REASON);
    }
    if raw
        .file_access
        .as_ref()
        .is_some_and(|access| access.outside_project.is_some())
    {
        push_drop(
            dropped,
            "file_access.outside_project",
            tier,
            USER_ONLY_REASON,
        );
    }
    if raw.url_fetch_allow_private.is_some() {
        push_drop(dropped, "url_fetch_allow_private", tier, USER_ONLY_REASON);
    }
    if raw.formatter_timeout_secs.is_some() {
        push_drop(dropped, "formatter_timeout_secs", tier, USER_ONLY_REASON);
    }
    if raw.type_checker_timeout_secs.is_some() {
        push_drop(dropped, "type_checker_timeout_secs", tier, USER_ONLY_REASON);
    }
    if raw.auto_update.is_some() {
        push_drop(dropped, "auto_update", tier, USER_ONLY_REASON);
    }
    if raw.bridge.is_some() {
        push_drop(dropped, "bridge", tier, USER_ONLY_REASON);
    }
    if raw.subc.is_some() {
        push_drop(dropped, "subc", tier, USER_ONLY_REASON);
    }
    if raw
        .pi
        .as_ref()
        .is_some_and(|pi| pi.external_access_ask == Some(false))
    {
        push_drop(
            dropped,
            "pi.external_access_ask",
            tier,
            "security: a project config may only turn the outside-access prompt on",
        );
    }

    if raw
        .backup
        .as_ref()
        .is_some_and(|backup| backup.enabled.is_some() || backup.max_depth.is_some())
    {
        push_drop(dropped, "backup", tier, USER_ONLY_REASON);
    }
    if raw.github.is_some() {
        push_drop(dropped, "github", tier, USER_ONLY_REASON);
    }
    if raw.gh_shim.is_some() {
        push_drop(dropped, "gh_shim", tier, USER_ONLY_REASON);
    }
    if let Some(remote_exec) = &raw.remote_exec {
        if remote_exec.enabled == Some(true) {
            push_drop(
                dropped,
                "remote_exec.enabled",
                tier,
                REMOTE_EXEC_PROJECT_REASON,
            );
        }
        if remote_exec.default_demand.is_some() {
            push_drop(
                dropped,
                "remote_exec.default_demand",
                tier,
                REMOTE_EXEC_PROJECT_REASON,
            );
        }
    }
    if raw
        .index
        .as_ref()
        .and_then(|index| index.roots.as_ref())
        .is_some()
    {
        push_drop(dropped, "index.roots", tier, USER_ONLY_REASON);
    }
    if let Some(sandbox) = &raw.sandbox {
        if sandbox.write_allow.is_some() {
            push_drop(dropped, "sandbox.write_allow", tier, USER_ONLY_REASON);
        }
        if sandbox.write_deny.is_some() {
            push_drop(dropped, "sandbox.write_deny", tier, USER_ONLY_REASON);
        }
        if sandbox.escape.is_some() {
            push_drop(dropped, "sandbox.escape", tier, USER_ONLY_REASON);
        }
        if sandbox.worker_escape_route == Some(crate::config::SandboxWorkerEscapeRoute::Head) {
            push_drop(
                dropped,
                "sandbox.worker_escape_route",
                tier,
                "a project may choose `person` but not `head`",
            );
        }
    }
    if raw.bash.as_ref().is_some_and(
        |bash| matches!(bash, features if features.changed_files.is_some_and(|mode| mode != crate::config::BashChangedFiles::Off)),
    ) {
        push_drop(dropped, "bash.changed_files", tier, "a project config may only turn changed-file reporting off");
    }
    if raw
        .bash
        .as_ref()
        .is_some_and(|bash| bash.match_unreadable_text.is_some())
    {
        push_drop(
            dropped,
            "bash.match_unreadable_text",
            tier,
            USER_ONLY_REASON,
        );
    }
    if raw
        .bash
        .as_ref()
        .is_some_and(|bash| bash.priority.is_some())
    {
        push_drop(dropped, "bash.priority", tier, USER_ONLY_REASON);
    }
    if raw
        .bash
        .as_ref()
        .is_some_and(|bash| matches!(bash, features if features.linux_scope.is_some()))
    {
        push_drop(dropped, "bash.linux_scope", tier, USER_ONLY_REASON);
    }
    if raw.bash.as_ref().is_some_and(
        |bash| matches!(bash, features if features.linux_scope_max_runtime_secs.is_some()),
    ) {
        push_drop(
            dropped,
            "bash.linux_scope_max_runtime_secs",
            tier,
            USER_ONLY_REASON,
        );
    }
    for tool in feature_config::normalize_tool_list(
        raw.disabled_tools
            .iter()
            .flatten()
            .filter(|tool| feature_config::is_project_protected_tool(tool))
            .cloned(),
    ) {
        push_drop(
            dropped,
            &format!("disabled_tools.{tool}"),
            tier,
            PROTECTED_TOOL_REASON,
        );
    }

    if let Some(semantic) = &raw.semantic {
        if semantic.backend.is_some() {
            push_drop(dropped, "semantic.backend", tier, SEMANTIC_SECRET_REASON);
        }
        if semantic.base_url.is_some() {
            push_drop(dropped, "semantic.base_url", tier, SEMANTIC_SECRET_REASON);
        }
        if semantic.query_timeout_ms.is_some() {
            push_drop(dropped, "semantic.query_timeout_ms", tier, USER_ONLY_REASON);
        }
    }

    if let Some(rerank) = raw
        .search
        .as_ref()
        .and_then(|search| search.rerank.as_ref())
    {
        // `backend: "off"` is the one accepted project value; everything else
        // could start a model download, reach an endpoint, read a credential
        // variable or change how much of the result list is reordered.
        if rerank
            .backend
            .is_some_and(|backend| backend != RerankBackendKind::Off)
        {
            push_drop(
                dropped,
                "search.rerank.backend",
                tier,
                RERANK_PROJECT_REASON,
            );
        }
        for (key, present) in [
            ("search.rerank.model", rerank.model.is_some()),
            ("search.rerank.endpoint", rerank.endpoint.is_some()),
            ("search.rerank.top_n", rerank.top_n.is_some()),
            ("search.rerank.timeout_ms", rerank.timeout_ms.is_some()),
        ] {
            if present {
                push_drop(dropped, key, tier, RERANK_PROJECT_REASON);
            }
        }
    }

    if let Some(lsp) = &raw.lsp {
        if lsp.servers.is_some() {
            push_drop(dropped, "lsp.servers", tier, LSP_USER_ONLY_REASON);
        }
        if lsp.versions.is_some() {
            push_drop(dropped, "lsp.versions", tier, LSP_USER_ONLY_REASON);
        }
        if lsp.auto_install.is_some() {
            push_drop(dropped, "lsp.auto_install", tier, LSP_USER_ONLY_REASON);
        }
        if lsp.grace_days.is_some() {
            push_drop(dropped, "lsp.grace_days", tier, LSP_USER_ONLY_REASON);
        }
        if lsp.disabled.is_some() {
            push_drop(dropped, "lsp.disabled", tier, LSP_USER_ONLY_REASON);
        }
    }
}

fn push_drop(dropped: &mut Vec<DroppedKey>, key: &str, tier: &str, reason: &str) {
    dropped.push(DroppedKey {
        key: key.to_string(),
        tier: tier.to_string(),
        reason: reason.to_string(),
    });
}

/// Apply merged core-domain fields onto a freshly defaulted `Config`. Absent
/// scalar fields therefore retain defaults, while semantic, inspect, and LSP
/// fields are fully resolved from the tiers. Process-state fields are not part
/// of `RawAftConfig` and are preserved separately by `resolve_config_onto`.
fn apply_resolved_config(
    raw: &RawAftConfig,
    config: &mut Config,
    warnings: &mut Vec<ConfigWarning>,
    mode: ConfigMode<'_>,
) -> Result<(), Vec<String>> {
    config.shell = raw.shell.clone().unwrap_or_default();
    config.text_overrides = raw
        .dev
        .as_ref()
        .and_then(|dev| dev.text_overrides.clone())
        .unwrap_or_default();
    if let Some(provider) = &config.shell.env_provider {
        provider.validate().map_err(|error| vec![error])?;
    }
    config.hashline_enabled = matches!(raw.edit_mode, Some(RawEditMode::Hashline));
    config.secrets.local.enabled = raw
        .secrets
        .as_ref()
        .and_then(|secrets| secrets.local.as_ref())
        .and_then(|local| local.enabled)
        .unwrap_or(false);
    config.durability.macos_full_sync = raw
        .durability
        .as_ref()
        .and_then(|durability| durability.macos_full_sync)
        .unwrap_or(false);
    // The user-base default has already been applied; an absent list here is
    // a resolver bug and must not silently become an empty (all-enabled) list.
    let Some(disabled_tools) = &raw.disabled_tools else {
        return Err(vec![
            "invalid_resolved_config:missing:disabled_tools".to_string()
        ]);
    };
    config.disabled_tools = feature_config::normalize_tool_list(disabled_tools.iter().cloned());
    config.aft_search_registered = config.tool_registered("aft_search");
    let indexes = raw.indexes.unwrap_or_default();
    let defaults = IndexesConfig::default();
    config.indexes = IndexesConfig {
        trigram: indexes.trigram.unwrap_or(defaults.trigram),
        semantic: indexes.semantic.unwrap_or(defaults.semantic),
        callgraph: indexes.callgraph.unwrap_or(defaults.callgraph),
    };
    if let Some(value) = raw.format_on_edit {
        config.format_on_edit = value;
    }
    if let Some(value) = raw.revision_reads {
        config.revision_reads = value;
    }
    if let Some(value) = raw.documents.as_ref().and_then(|documents| documents.scans) {
        config.documents_scans = value;
    }
    if let Some(value) = raw.formatter_timeout_secs {
        config.formatter_timeout_secs = value;
    }
    if let Some(value) = raw.type_checker_timeout_secs {
        config.type_checker_timeout_secs = value;
    }
    if let Some(value) = raw.validate_on_edit {
        config.validate_on_edit = Some(value.as_str().to_string());
    }
    if let Some(formatter) = &raw.formatter {
        let mut kept = HashMap::with_capacity(formatter.len());
        for (language, tool) in formatter {
            // Defense in depth: sanitize_formatter_map already dropped these
            // pairs per config file (with the tier warning), so nothing
            // reaches here; a silent skip keeps a resolver bug from ever
            // wiring nixfmt to a foreign language.
            if *tool == RawFormatter::Nixfmt && language != "nix" {
                continue;
            }
            kept.insert(language.clone(), tool.as_str().to_string());
        }
        config.formatter = kept;
    }
    if let Some(checker) = &raw.checker {
        config.checker = checker
            .iter()
            .map(|(language, checker)| (language.clone(), checker.as_str().to_string()))
            .collect();
    }
    if let Some(value) = raw
        .file_access
        .as_ref()
        .and_then(|access| access.outside_project)
    {
        config.file_access.outside_project = value;
    }
    if let Some(value) = raw.pi.as_ref().and_then(|pi| pi.external_access_ask) {
        config.pi_external_access_ask = value;
    }
    config.memory = raw.memory;
    if let Some(value) = raw.url_fetch_allow_private {
        config.url_fetch_allow_private = value;
    }
    let (embedding, rerank, connection) = match mode {
        ConfigMode::Standalone => (
            SemanticBackend::Fastembed,
            None,
            raw.subc
                .as_ref()
                .and_then(|subc| subc.connection_file.as_deref())
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        ),
        ConfigMode::Subc(connection) => (
            SemanticBackend::Synapse,
            Some(RerankBackendKind::Synapse),
            connection.map(Path::to_path_buf),
        ),
    };
    config.semantic = resolve_semantic_config(raw.semantic.as_ref(), embedding, connection);
    config.search = resolve_search_config(raw.search.as_ref(), rerank);
    config.inspect = resolve_inspect_config(raw.inspect.as_ref());
    config.backup = resolve_backup_config(raw.backup.as_ref());
    config.github = resolve_github_config(raw.github.as_ref(), warnings);
    config.gh_shim = resolve_gh_shim_config(raw.gh_shim.as_ref());

    config.git = resolve_git_config(raw.git.as_ref());
    config.sandbox = resolve_sandbox_config(raw.sandbox.as_ref());
    config.remote_exec = resolve_remote_exec_config(raw);
    resolve_lsp_config(raw, config);
    resolve_bash_fields(raw, config, warnings);
    Ok(())
}

fn provider_key_mode_errors(config: &Config, mode: ConfigMode<'_>) -> Vec<String> {
    let stack = matches!(mode, ConfigMode::Subc(_));
    let mut errors = Vec::new();
    let mut check = |prefix, key: Option<&ApiKeyReference>| {
        let Some(key) = key else { return };
        let vault = key.vault().is_some();
        if !stack && vault {
            errors.push(format!(
                "{prefix}.api_key: a {{vault:<credential id>}} reference needs the CortexKit stack"
            ));
        } else if stack && !vault {
            errors.push(format!("{prefix}.api_key: {}", VaultApiKey::INVALID));
        }
    };
    check("semantic", config.semantic.api_key.as_ref());
    if let Some(rerank) = &config.search.rerank {
        check("search.rerank", rerank.api_key.as_ref());
    }
    errors
}

fn resolve_index_config(raw: Option<&RawIndex>, warnings: &mut Vec<ConfigWarning>) -> IndexConfig {
    let Some(raw) = raw else {
        return IndexConfig::default();
    };
    let Some(roots) = raw.roots.as_ref() else {
        return IndexConfig::default();
    };

    let home = crate::environment::non_empty_os_var("HOME")
        .or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
        .map(PathBuf::from);
    let mut normalized_roots = Vec::with_capacity(roots.len());

    for (position, root) in roots.iter().enumerate() {
        for field in root.unknown.keys() {
            warnings.push(ConfigWarning {
                code: "unknown_index_root_field",
                key: "index.roots",
                tier: "user".to_string(),
                value: field.clone(),
                message: format!(
                    "Ignoring unknown field index.roots[{position}].{field}; only path and indexes are defined"
                ),
            });
        }

        let result = (|| -> Result<IndexRootConfig, String> {
            let path = root.path.as_deref().ok_or_else(|| {
                "index.roots entry is missing required string field path".to_string()
            })?;
            expand_index_root_path(path, home.as_deref())?;

            let indexes = root.indexes.as_ref().ok_or_else(|| {
                "index.roots entry is missing required non-empty indexes array".to_string()
            })?;
            if indexes.is_empty() {
                return Err("index.roots indexes must be a non-empty array".to_string());
            }

            let mut normalized = Vec::with_capacity(indexes.len() + 1);
            for name in indexes {
                let kind = IndexKind::from_name(name).ok_or_else(|| {
                    format!(
                        "index.roots indexes contains unknown name {name:?}; valid names: search, semantic, callgraph"
                    )
                })?;
                if normalized.contains(&kind) {
                    return Err(format!(
                        "index.roots indexes contains duplicate name {name:?}"
                    ));
                }
                normalized.push(kind);
            }
            if normalized.contains(&IndexKind::Semantic) && !normalized.contains(&IndexKind::Search)
            {
                normalized.push(IndexKind::Search);
                warnings.push(ConfigWarning {
                    code: "index_dependency_closure",
                    key: "index.roots",
                    tier: "user".to_string(),
                    value: path.to_string(),
                    message: format!(
                        "Added search to index.roots[{position}].indexes because semantic depends on search"
                    ),
                });
            }
            normalized.sort_unstable();
            Ok(IndexRootConfig {
                path: path.to_string(),
                indexes: normalized,
            })
        })();

        match result {
            Ok(root) => normalized_roots.push(root),
            Err(message) => {
                warnings.push(ConfigWarning {
                    code: "invalid_index_roots",
                    key: "index.roots",
                    tier: "user".to_string(),
                    value: position.to_string(),
                    message,
                });
                return IndexConfig::default();
            }
        }
    }

    IndexConfig {
        roots: normalized_roots,
    }
}

fn resolve_semantic_config(
    raw: Option<&RawSemantic>,
    default_backend: SemanticBackend,
    connection_file: Option<PathBuf>,
) -> SemanticBackendConfig {
    let mut semantic = SemanticBackendConfig::default();
    let backend = raw.and_then(|raw| raw.backend);
    semantic.backend = backend.unwrap_or(default_backend);
    if semantic.backend == SemanticBackend::Synapse {
        // An explicit choice of engine keeps discovery inside that engine.
        semantic.synapse_builtin_fallback = backend.is_none();
        semantic.model.clear();
    }
    semantic.subc_connection_file = connection_file;
    let Some(raw) = raw else {
        return semantic;
    };

    semantic.documents = raw.documents.unwrap_or_default();
    if let Some(value) = &raw.model {
        semantic.model = value.clone();
    }
    if let Some(value) = &raw.base_url {
        semantic.base_url = Some(value.clone());
    }
    if let Some(value) = &raw.api_key {
        semantic.api_key = Some(value.clone());
    }
    if let Some(value) = raw.timeout_ms {
        semantic.timeout_ms = value.min(MAX_SEMANTIC_TIMEOUT_MS);
    }
    if let Some(value) = &raw.query_instruction {
        semantic.query_instruction = value.clone();
    }
    if let Some(value) = raw.query_timeout_ms {
        semantic.query_timeout_ms =
            value.clamp(MIN_SEMANTIC_QUERY_TIMEOUT_MS, MAX_SEMANTIC_QUERY_TIMEOUT_MS);
    }
    if let Some(value) = raw.max_batch_size {
        semantic.max_batch_size = value.min(MAX_SEMANTIC_BATCH_SIZE);
    }
    if let Some(value) = raw.max_input_tokens {
        semantic.max_input_tokens = Some(value);
    }
    if let Some(value) = raw.max_files {
        semantic.max_files = value;
    }

    semantic
}

fn resolve_idle_config(raw: Option<&RawIdle>, warnings: &mut Vec<ConfigWarning>) -> IdleConfig {
    let mut idle = IdleConfig::default();
    let Some(raw) = raw else {
        return idle;
    };
    idle.root_ttl_minutes = resolve_clamped_minutes(
        raw.root_ttl_minutes.as_ref(),
        "idle.root_ttl_minutes",
        DEFAULT_IDLE_ROOT_TTL_MINUTES,
        MIN_IDLE_ROOT_TTL_MINUTES,
        MAX_IDLE_ROOT_TTL_MINUTES,
        warnings,
    );
    idle.checkout_hours = resolve_clamped_minutes(
        raw.checkout_hours.as_ref(),
        "idle.checkout_hours",
        crate::config::DEFAULT_IDLE_CHECKOUT_HOURS,
        crate::config::MIN_IDLE_CHECKOUT_HOURS,
        crate::config::MAX_IDLE_CHECKOUT_HOURS,
        warnings,
    );
    idle
}

/// An integer setting clamped to `min..=max`, with a warning when it is out
/// of range or not an integer. Used for the idle windows; the unit (minutes or
/// hours) is the caller's.
fn resolve_clamped_minutes(
    raw: Option<&Value>,
    key: &'static str,
    default: u32,
    min: u32,
    max: u32,
    warnings: &mut Vec<ConfigWarning>,
) -> u32 {
    let Some(value) = raw else {
        return default;
    };
    let Some(parsed) = json_integer(value) else {
        warnings.push(ConfigWarning {
            code: "invalid_idle_ttl",
            key,
            tier: "config".to_string(),
            value: value.to_string(),
            message: format!("{key} must be an integer; using default {default}"),
        });
        return default;
    };
    let clamped = parsed.clamp(i64::from(min), i64::from(max)) as u32;
    if i64::from(clamped) != parsed {
        warnings.push(ConfigWarning {
            code: "clamped_idle_ttl",
            key,
            tier: "config".to_string(),
            value: parsed.to_string(),
            message: format!("{key}={parsed} is outside {min}..={max}; clamped to {clamped}"),
        });
    }
    clamped
}

fn resolve_clamped_bash_watch_sync_max_ms(
    raw: Option<u64>,
    warnings: &mut Vec<ConfigWarning>,
) -> u64 {
    let Some(raw) = raw else {
        return DEFAULT_BASH_WATCH_SYNC_MAX_MS;
    };
    let clamped = raw.clamp(MIN_BASH_WATCH_SYNC_MAX_MS, MAX_BASH_WATCH_SYNC_MAX_MS);
    if clamped != raw {
        warnings.push(ConfigWarning {
            code: "clamped_bash_watch_sync_max_ms",
            key: "bash.watch_sync_max_ms",
            tier: "config".to_string(),
            value: raw.to_string(),
            message: format!(
                "bash.watch_sync_max_ms={raw} is outside {MIN_BASH_WATCH_SYNC_MAX_MS}..={MAX_BASH_WATCH_SYNC_MAX_MS}; clamped to {clamped}"
            ),
        });
    }
    clamped
}

fn json_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if number.is_i64() => number.as_i64(),
        Value::Number(number) if number.is_u64() => {
            number.as_u64().and_then(|value| i64::try_from(value).ok())
        }
        _ => None,
    }
}

fn resolve_inspect_config(raw: Option<&RawInspect>) -> InspectConfig {
    let mut inspect = InspectConfig::default();
    let Some(raw) = raw else {
        return inspect;
    };
    if let Some(enabled) = raw.enabled {
        inspect.enabled = enabled;
    }
    if let Some(categories) = &raw.categories {
        inspect.categories = serde_json::from_value(serde_json::to_value(categories).unwrap())
            .expect("validated inspect categories");
    }
    if let Some(value) = raw.diagnostics_timeout_ms {
        inspect.diagnostics_timeout_ms = value.clamp(
            MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
            MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
        );
    }
    if let Some(value) = raw.tier2_pass_timeout_ms {
        inspect.tier2_pass_timeout_ms = value;
    }
    if let Some(expected_mirrors) = raw
        .duplicates
        .as_ref()
        .and_then(|duplicates| duplicates.expected_mirrors.clone())
    {
        inspect.duplicates.expected_mirrors = expected_mirrors
            .into_iter()
            .map(|pair| [pair.source, pair.mirror])
            .collect();
    }
    inspect
}

fn resolve_backup_config(raw: Option<&RawBackup>) -> BackupConfig {
    let mut backup = BackupConfig::default();
    if let Some(raw) = raw {
        if raw.enabled.is_some() {
            backup.enabled = raw.enabled;
        }
        if raw.max_depth.is_some() {
            backup.max_depth = raw.max_depth;
        }
        if raw.max_file_size.is_some() {
            backup.max_file_size = raw.max_file_size;
        }
    }
    backup
}

fn resolve_github_config(
    raw: Option<&RawGithub>,
    warnings: &mut Vec<ConfigWarning>,
) -> GithubConfig {
    let mut github = GithubConfig::default();
    match raw.and_then(|raw| raw.shim) {
        Some(value) => github.shim = value,
        None => github.shim_automatic = true,
    }
    if let Some(value) = raw.and_then(|raw| raw.read) {
        github.read = value;
    }
    if let Some(value) = raw.and_then(|raw| raw.write) {
        github.write = value;
    }

    // Write implies read; the legacy `github.enabled` master was translated
    // into explicit leaves before this point.
    if github.write && !github.read {
        github.read = true;
        warnings.push(ConfigWarning {
            code: "github_write_requires_read",
            key: "github.write",
            tier: "user".to_string(),
            value: "true".to_string(),
            message: "github.write=true requires github.read=true; treating github.read as enabled"
                .to_string(),
        });
    }

    github
}

fn resolve_gh_shim_config(raw: Option<&RawGhShim>) -> GhShimConfig {
    let mut gh_shim = GhShimConfig::default();
    gh_shim.binary_path = raw
        .and_then(|raw| raw.binary_path.as_ref())
        .map(PathBuf::from);
    gh_shim
}

fn resolve_git_config(raw: Option<&RawGit>) -> GitConfig {
    GitConfig {
        co_author: raw
            .and_then(|raw| raw.co_author.clone())
            .unwrap_or_else(|| "off".to_string()),
    }
}

fn resolve_sandbox_config(raw: Option<&RawSandbox>) -> SandboxConfig {
    let Some(raw) = raw else {
        return SandboxConfig::default();
    };
    let defaults = crate::config::SandboxRoles::default();
    SandboxConfig {
        profile: crate::config::SandboxRoles {
            worker: raw
                .profile
                .as_ref()
                .and_then(|profile| profile.worker)
                .unwrap_or(defaults.worker),
            head: raw
                .profile
                .as_ref()
                .and_then(|profile| profile.head)
                .unwrap_or(defaults.head),
        },
        profile_explicit: crate::config::SandboxProfileExplicit {
            worker: raw
                .profile
                .as_ref()
                .is_some_and(|profile| profile.worker.is_some()),
            head: raw
                .profile
                .as_ref()
                .is_some_and(|profile| profile.head.is_some()),
            head_off_from_project: false,
        },
        write_allow: raw.write_allow.clone().unwrap_or_default(),
        write_deny: raw.write_deny.clone().unwrap_or_default(),
        read_deny: raw.read_deny.clone().unwrap_or_default(),
        close_cortexkit_data: raw.close_cortexkit_data.unwrap_or_default(),
        escape: raw.escape.unwrap_or_default(),
        programs: raw.programs.clone().unwrap_or_default(),
        worker_escape_route: raw.worker_escape_route.unwrap_or_default(),
    }
}

fn resolve_remote_exec_config(raw: &RawAftConfig) -> RemoteExecConfig {
    let user = raw.remote_exec.as_ref();
    RemoteExecConfig {
        enabled: user.and_then(|r| r.enabled) == Some(true) && !raw.remote_exec_project_off,
        default_demand: user.and_then(|r| r.default_demand.clone()),
        project_off: raw.remote_exec_project_off,
    }
}

fn resolve_lsp_config(raw: &RawAftConfig, config: &mut Config) {
    let lsp = raw.lsp.as_ref();
    config.lsp_idle_minutes = lsp_idle_minutes(lsp.and_then(|lsp| lsp.idle_minutes));
    config.lsp_idle_shutdown = lsp.and_then(|lsp| lsp.idle_shutdown).unwrap_or(true);
    config.lsp_max_servers = lsp.and_then(|lsp| lsp.max_servers).unwrap_or(8);
    config.lsp_worker_rust_analyzers = worker_rust_analyzer_limit(lsp);
    config.lsp_auto_install = lsp.and_then(|lsp| lsp.auto_install).unwrap_or(true);
    config.lsp_grace_days = lsp
        .and_then(|lsp| lsp.grace_days)
        .unwrap_or(crate::config::DEFAULT_LSP_GRACE_DAYS);
    config.lsp_versions = lsp.and_then(|lsp| lsp.versions.clone()).unwrap_or_default();
    config.lsp_install_disabled = lsp
        .and_then(|lsp| lsp.disabled.as_ref())
        .into_iter()
        .flatten()
        .map(|value| value.to_ascii_lowercase())
        .collect();
    let mut disabled = config.lsp_install_disabled.clone();
    let mut experimental_ty = raw
        .experimental
        .as_ref()
        .and_then(|experimental| experimental.lsp_ty);

    match lsp.and_then(|lsp| lsp.python).unwrap_or(RawPythonLsp::Auto) {
        RawPythonLsp::Ty => {
            experimental_ty = Some(true);
            disabled.insert("python".to_string());
        }
        RawPythonLsp::Pyright => {
            experimental_ty = Some(false);
            disabled.insert("ty".to_string());
        }
        RawPythonLsp::Auto => {}
    }

    if let Some(value) = experimental_ty {
        config.experimental_lsp_ty = value;
    }

    if let Some(value) = lsp.and_then(|lsp| lsp.diagnostics_on_edit) {
        config.diagnostics_on_edit = value;
    }

    if let Some(servers) = lsp.and_then(|lsp| lsp.servers.as_ref()) {
        let invalid = &mut config.invalid_lsp_initialization_options;
        config.lsp_servers = servers
            .iter()
            .map(|(id, server)| UserServerDef {
                id: id.clone(),
                extensions: server
                    .extensions
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|extension| extension.trim_start_matches('.').to_string())
                    .collect(),
                binary: server.binary.clone().unwrap_or_default(),
                args: server.args.clone().unwrap_or_default(),
                root_markers: server
                    .root_markers
                    .clone()
                    .unwrap_or_else(|| vec![".git".to_string()]),
                env: server.env.clone().unwrap_or_default(),
                initialization_options: server.initialization_options.as_deref().and_then(|text| {
                    match serde_json::from_str(text) {
                        Ok(options) => Some(options),
                        Err(_) => {
                            invalid.push(id.clone());
                            None
                        }
                    }
                }),
                disabled: server.disabled.unwrap_or(false),
            })
            .collect();
    }

    if !disabled.is_empty() {
        config.disabled_lsp = disabled;
    }
}

fn lsp_idle_minutes(value: Option<i64>) -> u32 {
    use crate::config::{DEFAULT_LSP_IDLE_MINUTES, MAX_LSP_IDLE_MINUTES, MIN_LSP_IDLE_MINUTES};
    value.unwrap_or(i64::from(DEFAULT_LSP_IDLE_MINUTES)).clamp(
        i64::from(MIN_LSP_IDLE_MINUTES),
        i64::from(MAX_LSP_IDLE_MINUTES),
    ) as u32
}

/// A validated `bash.env` map together with the tier it was written at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredBashEnv {
    pub names: BTreeMap<String, String>,
    pub tier: crate::bash_env::BashEnvTier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedBashConfig {
    changed_files: crate::config::BashChangedFiles,
    enabled: bool,
    rewrite: bool,
    compress: bool,
    background: bool,
    host_fallback: bool,
    subagent_background: bool,
    detach_on_user_message: bool,
    db_schema_hints: bool,
    long_running_reminder_enabled: Option<bool>,
    long_running_reminder_interval_ms: Option<u64>,
    foreground_wait_window_ms: u64,
    watch_sync_max_ms: u64,
    worker_wait_max_ms: u64,
    priority: crate::config::CommandPriority,
    linux_scope: bool,
    linux_scope_max_runtime_secs: u64,
    memory_limit_mib: Option<u64>,
    disclaim_privacy: bool,
    powershell_tool: bool,
    env: BTreeMap<String, String>,
    project_env: BTreeMap<String, String>,
    runon_env: Vec<String>,
}

fn resolve_bash_fields(raw: &RawAftConfig, config: &mut Config, warnings: &mut Vec<ConfigWarning>) {
    let bash = resolve_bash_config(raw, warnings);
    // `subagent_background` is plugin-owned; Rust resolves it only to accept
    // and merge the same config.
    let _plugin_only = bash.subagent_background;
    config.bash.enabled = bash.enabled;
    config.bash.changed_files = bash.changed_files;
    config.bash.project_filters = raw
        .bash
        .as_ref()
        .and_then(|bash| bash.project_filters)
        .unwrap_or_default();
    config.bash.host_fallback = bash.host_fallback;
    config.bash.detach_on_user_message = bash.detach_on_user_message;
    config.bash.db_schema_hints = bash.db_schema_hints;
    config.bash.watch_sync_max_ms = bash.watch_sync_max_ms;
    config.bash.worker_wait_max_ms = bash.worker_wait_max_ms;
    config.bash.priority = bash.priority;
    config.bash.linux_scope = bash.linux_scope;
    config.bash.linux_scope_max_runtime_secs = bash.linux_scope_max_runtime_secs;
    config.bash.memory_limit_mib = bash.memory_limit_mib;
    config.bash.disclaim_privacy = bash.disclaim_privacy;
    config.bash.powershell_tool = bash.powershell_tool;
    config.bash.env = bash.env;
    config.bash.project_env = bash.project_env;
    if let Some(raw) = &raw.bash {
        config.bash.filters = raw.filters.clone().unwrap_or_default();
        config.bash.project_filter_settings =
            raw.project_filter_settings.clone().unwrap_or_default();
    } else {
        config.bash.filters.clear();
        config.bash.project_filter_settings.clear();
    }
    config.bash.project_settings_stamped = false;
    config.bash.runon_env = bash.runon_env;
    config.experimental_bash_rewrite = bash.rewrite;
    config.experimental_bash_compress = bash.compress;
    config.experimental_bash_background = bash.background;
    config.foreground_wait_window_ms = bash.foreground_wait_window_ms;
    if let Some(value) = bash.long_running_reminder_enabled {
        config.bash_long_running_reminder_enabled = value;
    }
    if let Some(value) = bash.long_running_reminder_interval_ms {
        config.bash_long_running_reminder_interval_ms = value;
    }
}

fn resolve_bash_config(
    raw: &RawAftConfig,
    warnings: &mut Vec<ConfigWarning>,
) -> ResolvedBashConfig {
    let top = raw.bash.as_ref();

    let top_features = top;
    let reminder_enabled = top_features.and_then(|features| features.long_running_reminder_enabled);
    let reminder_interval =
        top_features.and_then(|features| features.long_running_reminder_interval_ms);
    let top_host_fallback = top_features
        .and_then(|features| features.host_fallback)
        .unwrap_or(false);
    let top_subagent_background = top_features
        .and_then(|features| features.subagent_background)
        .unwrap_or(true);
    let top_detach_on_user_message = top_features
        .and_then(|features| features.detach_on_user_message)
        .unwrap_or(true);
    let raw_foreground_wait = top_features.and_then(|features| features.foreground_wait_window_ms);
    let raw_watch_sync_max = top_features.and_then(|features| features.watch_sync_max_ms);
    let watch_sync_max_ms = resolve_clamped_bash_watch_sync_max_ms(raw_watch_sync_max, warnings);
    // Below-minimum values never get here: the raw schema rejects them, which
    // drops the `bash` block like any other invalid value.
    let worker_wait_max_ms = top_features
        .and_then(|features| features.worker_wait_max_ms)
        .unwrap_or(DEFAULT_BASH_WORKER_WAIT_MAX_MS);
    let top_linux_scope = top_features
        .and_then(|features| features.linux_scope)
        .unwrap_or(true);
    let top_powershell_tool = top_features
        .and_then(|features| features.powershell_tool)
        .unwrap_or(false);
    let foreground_wait_window_ms = raw_foreground_wait
        .unwrap_or(FOREGROUND_WAIT_WINDOW_DEFAULT_MS)
        .max(FOREGROUND_WAIT_WINDOW_MIN_MS);

    let base = ResolvedBashConfig {
        changed_files: top_features
            .and_then(|features| features.changed_files)
            .unwrap_or_default(),
        enabled: false,
        rewrite: false,
        compress: false,
        background: false,
        host_fallback: false,
        subagent_background: true,
        detach_on_user_message: true,
        db_schema_hints: top_features
            .and_then(|features| features.db_schema_hints)
            .unwrap_or(true),
        long_running_reminder_enabled: reminder_enabled,
        long_running_reminder_interval_ms: reminder_interval,
        foreground_wait_window_ms,
        watch_sync_max_ms,
        worker_wait_max_ms,
        priority: top_features
            .and_then(|features| features.priority)
            .unwrap_or_default(),
        linux_scope: top_linux_scope,
        linux_scope_max_runtime_secs: top_features
            .and_then(|features| features.linux_scope_max_runtime_secs)
            .unwrap_or(crate::config::DEFAULT_LINUX_SCOPE_MAX_RUNTIME_SECS),
        memory_limit_mib: top_features.and_then(|features| features.memory_limit_mib),
        disclaim_privacy: top_features
            .and_then(|features| features.disclaim_privacy)
            .unwrap_or(false),
        powershell_tool: false,
        env: BTreeMap::new(),
        project_env: BTreeMap::new(),
        runon_env: Vec::new(),
    };

    match top {
        Some(features) => ResolvedBashConfig {
            enabled: features.enabled.unwrap_or(true),
            rewrite: features.rewrite.unwrap_or(true),
            compress: features.compress.unwrap_or(true),
            background: features.background.unwrap_or(true),
            host_fallback: top_host_fallback,
            subagent_background: top_subagent_background,
            detach_on_user_message: top_detach_on_user_message,
            powershell_tool: top_powershell_tool,
            env: features.env.clone().unwrap_or_default(),
            project_env: features.project_env.clone().unwrap_or_default(),
            runon_env: features.runon_env.clone().unwrap_or_default(),
            ..base
        },
        None => ResolvedBashConfig {
            enabled: true,
            rewrite: true,
            compress: true,
            background: true,
            ..base
        },
    }
}

fn deserialize_opt_git_co_author<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|value| {
            normalize_git_co_author(&value).ok_or_else(|| {
                de::Error::custom(
                    "git.co_author must be 'off', 'auto', or an explicit 'Name <email>' identity",
                )
            })
        })
        .transpose()
}

fn deserialize_opt_trimmed_non_empty_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|value| {
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                Err(de::Error::custom("must be a non-empty string"))
            } else {
                Ok(trimmed)
            }
        })
        .transpose()
}

fn deserialize_opt_trimmed_non_empty_string_vec<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Vec<String>>::deserialize(deserializer)?;
    value
        .map(|values| {
            values
                .into_iter()
                .map(|value| {
                    let trimmed = value.trim().to_string();
                    if trimmed.is_empty() {
                        Err(de::Error::custom("array entries must be non-empty strings"))
                    } else {
                        Ok(trimmed)
                    }
                })
                .collect()
        })
        .transpose()
}

fn deserialize_opt_lsp_extensions<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Vec<String>>::deserialize(deserializer)?;
    value
        .map(|values| {
            if values.is_empty() {
                return Err(de::Error::custom(
                    "extensions must contain at least one entry",
                ));
            }
            values
                .into_iter()
                .map(|value| {
                    let trimmed = value.trim().to_string();
                    if trimmed.is_empty() || trimmed.trim_start_matches('.').is_empty() {
                        Err(de::Error::custom(
                            "extension must include characters other than leading dots",
                        ))
                    } else {
                        Ok(trimmed)
                    }
                })
                .collect()
        })
        .transpose()
}

fn deserialize_opt_lsp_servers<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, RawLspServerEntry>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<BTreeMap<String, RawLspServerEntry>>::deserialize(deserializer)?;
    value
        .map(|entries| {
            entries
                .into_iter()
                .map(|(key, value)| {
                    let trimmed = key.trim().to_string();
                    if trimmed.is_empty() {
                        Err(de::Error::custom(
                            "lsp.servers keys must be non-empty strings",
                        ))
                    } else {
                        Ok((trimmed, value))
                    }
                })
                .collect()
        })
        .transpose()
}

fn deserialize_opt_versions_map<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<HashMap<String, String>>::deserialize(deserializer)?;
    value
        .map(|entries| {
            entries
                .into_iter()
                .map(|(key, value)| {
                    let trimmed_key = key.trim().to_string();
                    let trimmed_value = value.trim().to_string();
                    if trimmed_key.is_empty() || trimmed_value.is_empty() {
                        Err(de::Error::custom(
                            "lsp.versions keys and values must be non-empty strings",
                        ))
                    } else {
                        Ok((trimmed_key, trimmed_value))
                    }
                })
                .collect()
        })
        .transpose()
}

fn deserialize_opt_positive_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    match value {
        Some(0) => Err(de::Error::custom("must be a positive integer")),
        other => Ok(other),
    }
}

fn deserialize_opt_linux_scope_max_runtime_secs<'de, D>(
    deserializer: D,
) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)
        .map_err(|error| de::Error::custom(format!("linux_scope_max_runtime_secs: {error}")))?;
    if value.is_some_and(|value| !(1..=4_294_967_295).contains(&value)) {
        return Err(de::Error::custom(
            "linux_scope_max_runtime_secs must be from 1 to 4294967295",
        ));
    }
    Ok(value)
}

fn deserialize_opt_memory_limit_mib<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    if value.is_some_and(|value| value == 0 || value > 4_294_967_295) {
        return Err(serde::de::Error::custom(
            "expected memory limit in MiB from 1 to 4294967295",
        ));
    }
    Ok(value)
}

fn deserialize_opt_positive_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = deserialize_opt_positive_u64(deserializer)?;
    value
        .map(|value| usize::try_from(value).map_err(|_| de::Error::custom("value is too large")))
        .transpose()
}

fn deserialize_opt_timeout_secs<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    match value {
        Some(value) if !(1..=600).contains(&value) => {
            Err(de::Error::custom("timeout must be in 1..=600 seconds"))
        }
        Some(value) => u32::try_from(value)
            .map(Some)
            .map_err(|_| de::Error::custom("timeout is too large")),
        None => Ok(None),
    }
}

fn deserialize_opt_bridge_request_timeout_ms<'de, D>(
    deserializer: D,
) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    match value {
        Some(value) if value < 1_000 => Err(de::Error::custom(
            "bridge.request_timeout_ms must be at least 1000",
        )),
        other => Ok(other),
    }
}

fn deserialize_opt_worker_wait_max_ms<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    match value {
        Some(value) if value < MIN_BASH_WORKER_WAIT_MAX_MS => Err(de::Error::custom(format!(
            "bash.worker_wait_max_ms must be at least {MIN_BASH_WORKER_WAIT_MAX_MS}"
        ))),
        other => Ok(other),
    }
}

fn deserialize_opt_inspect_categories<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, bool>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<BTreeMap<String, bool>>::deserialize(deserializer)?;
    if let Some(categories) = &value {
        if categories
            .keys()
            .any(|key| !InspectCategories::KEYS.contains(&key.as_str()))
        {
            return Err(de::Error::custom("unknown inspect category"));
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn nixfmt_is_a_recognized_formatter_and_reaches_the_resolved_map() {
        let raw = serde_json::from_str::<super::RawAftConfig>(r#"{"formatter":{"nix":"nixfmt"}}"#);
        assert!(raw.is_ok(), "formatter.nix must accept nixfmt: {raw:?}");

        let result = super::resolve_config_for_harness(
            &[tier("user", r#"{"formatter":{"nix":"nixfmt"}}"#)],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.formatter.get("nix").map(String::as_str),
            Some("nixfmt")
        );
        assert!(
            !result
                .dropped
                .iter()
                .any(|dropped| dropped.key.starts_with("formatter")),
            "formatter.nix must not be dropped: {:?}",
            result.dropped
        );
    }

    #[test]
    fn nixfmt_under_a_foreign_language_key_is_refused_at_config_read() {
        // A raw config pairing nixfmt with another language must not survive
        // into the resolved map: keeping it would silently disable that
        // language's own formatter detection (here: rustfmt).
        let result = super::resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"formatter":{"rust":"nixfmt","nix":"nixfmt"}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.formatter.get("nix").map(String::as_str),
            Some("nixfmt"),
            "the nix key must keep nixfmt"
        );
        assert!(
            !result.config.formatter.contains_key("rust"),
            "formatter.rust = nixfmt must be refused, not kept: {:?}",
            result.config.formatter
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.message.contains("formatter.rust")),
            "the refusal must be reported as a warning: {:?}",
            result.warnings
        );
    }

    #[test]
    fn nixfmt_refusal_drops_only_the_bad_entry_of_a_mixed_map() {
        // The bad pair must not take its healthy siblings down with it:
        // formatter.nix and formatter.go are valid and keep working even
        // though formatter.rust is dropped.
        let result = super::resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"formatter":{"rust":"nixfmt","nix":"nixfmt","go":"gofmt"}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.formatter.get("nix").map(String::as_str),
            Some("nixfmt")
        );
        assert_eq!(
            result.config.formatter.get("go").map(String::as_str),
            Some("gofmt")
        );
        assert!(!result.config.formatter.contains_key("rust"));
    }

    #[test]
    fn nixfmt_refusal_keeps_the_lower_files_value_for_that_language() {
        // A project's bad pair must not erase the user's valid setting:
        // the refusal happens per file before the tiers merge, so the
        // user's formatter.rust = "none" survives and detection stays off.
        let result = super::resolve_config_for_harness(
            &[
                tier("user", r#"{"formatter":{"rust":"none"}}"#),
                tier("project", r#"{"formatter":{"rust":"nixfmt"}}"#),
            ],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.formatter.get("rust").map(String::as_str),
            Some("none"),
            "the user's rust = none must survive the project's bad pair: {:?}",
            result.config.formatter
        );
        let refusal = result
            .warnings
            .iter()
            .find(|warning| warning.message.contains("formatter.rust"));
        assert!(
            refusal.is_some_and(|warning| warning.tier == "project"),
            "the refusal must be reported against the file that set it: {:?}",
            result.warnings
        );
    }

    #[test]
    fn nixfmt_refusal_at_the_top_level_is_reported_when_a_block_replaces_the_map() {
        // The active harness block's formatter map replaces this file's own
        // map. The top-level bad pair is still written in this file, so the
        // refusal must warn even though the replacement discards the entry.
        let result = super::resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"formatter":{"rust":"nixfmt"},"harnesses":{"opencode":{"formatter":{"nix":"nixfmt"}}}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.formatter.get("nix").map(String::as_str),
            Some("nixfmt")
        );
        assert!(!result.config.formatter.contains_key("rust"));
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.message.contains("formatter.rust")),
            "the shadowed top-level refusal must still warn: {:?}",
            result.warnings
        );
    }

    #[test]
    fn nixfmt_refusal_in_a_harness_block_names_the_block_and_keeps_its_rest() {
        // A pair written under harnesses.opencode.formatter is dropped from
        // the block (the block's other formatter entries survive) and the
        // warning points at the block, not at a top-level key nobody wrote.
        let result = super::resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"formatter":{"rust":"none"},"harnesses":{"opencode":{"formatter":{"rust":"nixfmt","go":"gofmt"}}}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.formatter.get("go").map(String::as_str),
            Some("gofmt"),
            "the block's valid entry must survive its bad sibling: {:?}",
            result.config.formatter
        );
        let refusal = result.warnings.iter().find(|warning| {
            warning
                .message
                .contains("harnesses.opencode.formatter.rust")
        });
        assert!(
            refusal.is_some_and(|warning| warning.tier == "user"),
            "the refusal must name the block that set it: {:?}",
            result.warnings
        );
    }

    #[test]
    fn a_harness_block_emptied_by_refusal_leaves_the_files_formatters_intact() {
        // "Override these entries" must not become "clear the map" when every
        // entry was refused; an explicit {} still clears, as written.
        let emptied = super::resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"formatter":{"rust":"none","python":"ruff"},"harnesses":{"opencode":{"formatter":{"rust":"nixfmt"}}}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(emptied.errors.is_empty(), "{:?}", emptied.errors);
        assert_eq!(
            emptied
                .config
                .formatter
                .get("rust")
                .map(String::as_str)
                .zip(emptied.config.formatter.get("python").map(String::as_str)),
            Some(("none", "ruff")),
            "refusal must not clear the file's own map: {:?}",
            emptied.config.formatter
        );
        let explicit_empty = super::resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"formatter":{"rust":"none"},"harnesses":{"opencode":{"formatter":{}}}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(
            explicit_empty.errors.is_empty() && explicit_empty.config.formatter.is_empty(),
            "an explicit empty block must still clear: {:?}",
            explicit_empty.config.formatter
        );
    }

    #[test]
    fn storage_cache_dir_is_a_recognized_user_setting() {
        let raw = serde_json::from_str::<super::RawAftConfig>(
            r#"{"storage":{"cache_dir":{"kind":"dir","path":"/cache/aft"}}}"#,
        );
        assert!(raw.is_ok(), "storage.cache_dir must be recognized: {raw:?}");
    }

    #[test]
    fn storage_cache_dir_rejects_malformed_choices() {
        for choice in [
            r#"{"kind":"other"}"#,
            r#"{"kind":"dir"}"#,
            r#"{"kind":"main_disk","path":"/unexpected"}"#,
        ] {
            let candidate = tier(
                "user",
                &format!(r#"{{"storage":{{"cache_dir":{choice}}}}}"#),
            );
            assert!(strict_tier_error(&candidate, None).is_some(), "{choice}");
            let result = resolve_config(&[candidate]);
            assert_eq!(
                result.errors,
                ["invalid_cache_config: storage.cache_dir"],
                "{choice}"
            );
            assert!(result.config.cache_config_unknown.is_some(), "{choice}");
            assert!(!result.config.cache_dir_opt_out, "{choice}");
        }
    }

    #[test]
    fn storage_cache_dir_project_and_harness_choices_are_dropped() {
        for choice in [
            r#"{"kind":"default"}"#,
            r#"{"kind":"main_disk"}"#,
            r#"{"kind":"dir","path":"~/do-not-use"}"#,
        ] {
            let storage = format!(r#""storage":{{"cache_dir":{choice}}}"#);
            let result = resolve_config_for_harness(
                &[
                    tier(
                        "user",
                        &format!(r#"{{"harnesses":{{"pi":{{{storage}}}}}}}"#),
                    ),
                    tier("project", &format!(r#"{{{storage}}}"#)),
                ],
                Some(&Harness::Pi),
            );
            assert!(result.errors.is_empty(), "{choice}: {:?}", result.errors);
            assert!(result.config.cache_dir.is_none());
            assert!(!result.config.cache_dir_opt_out);
            for tier in ["user", "project"] {
                assert!(result
                    .dropped
                    .iter()
                    .any(|drop| drop.tier == tier && drop.key == "storage.cache_dir"));
            }
        }
    }

    #[test]
    fn memory_config_only_user_base_selects_machine_limits() {
        use crate::memory_profile::MemoryMode;
        for (name, expected) in [
            ("lean", MemoryMode::Lean),
            ("balanced", MemoryMode::Balanced),
        ] {
            for harness in [Harness::Pi, Harness::Opencode] {
                let result = resolve_config_for_harness(
                    &[
                        tier(
                            "user",
                            &format!(
                                r#"{{"memory":"{name}","harnesses":{{"pi":{{"memory":{{}},"sandbox":{{"profile":{{"worker":"strict"}}}}}},"opencode":{{"memory":null,"sandbox":{{"profile":{{"worker":"strict"}}}}}}}}}}"#
                            ),
                        ),
                        tier(
                            "project",
                            r#"{"memory":5,"harnesses":{"pi":{"memory":"fast"},"opencode":{"memory":"lean"}}}"#,
                        ),
                    ],
                    Some(&harness),
                );
                assert!(result.errors.is_empty(), "{:?}", result.errors);
                assert_eq!(result.config.memory, Some(expected));
                assert!(result
                    .dropped
                    .iter()
                    .any(|drop| drop.key == "memory" && drop.tier == "user"));
                assert!(result
                    .dropped
                    .iter()
                    .any(|drop| drop.key == "memory" && drop.tier == "project"));
            }
        }
        let project = resolve_config(&[tier("project", r#"{"memory":"lean"}"#)]);
        assert!(project.errors.is_empty());
        assert_eq!(project.config.memory, None);
    }

    #[test]
    fn storage_cache_dir_only_user_base_can_select_storage_wide_root() {
        let result = super::resolve_config_for_harness(&[
            super::ConfigTier { tier: "user".into(), source: "user".into(), doc: r#"{"storage":{"cache_dir":"/cache/base"},"harnesses":{"pi":{"storage":{"cache_dir":"/cache/pi"}}}}"#.into() },
            super::ConfigTier { tier: "project".into(), source: "project".into(), doc: r#"{"storage":{"cache_dir":"/evil"},"harnesses":{"pi":{"storage":{"cache_dir":"/evil/pi"}}}}"#.into() },
        ], Some(&crate::harness::Harness::Pi));
        assert!(result.errors.is_empty());
        assert_eq!(
            result.config.cache_dir,
            Some(std::path::PathBuf::from("/cache/base"))
        );
        assert!(result
            .dropped
            .iter()
            .any(|dropped| dropped.key == "storage.cache_dir"));
    }

    #[test]
    fn cache_dir_and_bash_env_keep_distinct_harness_trust_rules() {
        // `storage.cache_dir` is storage-wide: only the user-tier base may set
        // it, at either level. `bash.env` has its own per-tier rule: a harness
        // block merges names, and a project's names are carried for the
        // per-command trust check instead of being dropped. The two rules must
        // not borrow from each other.
        for harness in [
            crate::harness::Harness::Opencode,
            crate::harness::Harness::Pi,
        ] {
            let result = super::resolve_config_for_harness(
                &[
                    tier(
                        "user",
                        r#"{
                        "storage":{"cache_dir":"/cache/base"},
                        "bash":{"env":{"TZ":"UTC"}},
                        "harnesses":{
                            "opencode":{"storage":{"cache_dir":"/cache/override"},"bash":{"env":{"TZ":"Etc/GMT"}}},
                            "pi":{"storage":{"cache_dir":"/cache/override"},"bash":{"env":{"TZ":"Etc/GMT"}}}
                        }
                    }"#,
                    ),
                    tier(
                        "project",
                        r#"{
                        "storage":{"cache_dir":"/evil"},
                        "bash":{"env":{"PROJECT_MARKER":"/evil/marker"}},
                        "harnesses":{
                            "opencode":{"storage":{"cache_dir":"/evil/override"},"bash":{"env":{"TZ":"project"}}},
                            "pi":{"storage":{"cache_dir":"/evil/override"},"bash":{"env":{"TZ":"project"}}}
                        }
                    }"#,
                    ),
                ],
                Some(&harness),
            );
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            // Only the user-tier base selects the cache root, at either level.
            assert_eq!(result.config.cache_dir, Some("/cache/base".into()));
            assert!(result
                .dropped
                .iter()
                .any(|drop| drop.key == "storage.cache_dir" && drop.tier == "user"));
            assert!(result
                .dropped
                .iter()
                .any(|drop| drop.key == "storage.cache_dir" && drop.tier == "project"));
            // The harness block merges its `bash.env` name over the base one.
            assert_eq!(result.config.bash.env.len(), 1);
            assert_eq!(result.config.bash.env["TZ"], "Etc/GMT");
            // The project's names are carried for the per-command trust check,
            // never merged into the user map and never reported as dropped.
            assert_eq!(
                result.config.bash.project_env.get("TZ").map(String::as_str),
                Some("project")
            );
            assert!(result
                .config
                .bash
                .project_env
                .contains_key("PROJECT_MARKER"));
            assert!(!result.dropped.iter().any(|drop| drop.key == "bash.env"));
        }
    }

    #[test]
    fn cache_dir_stays_fenced_when_bash_env_rejects_the_user_config() {
        for in_harness in [false, true] {
            let mut document = serde_json::json!({"storage":{"cache_dir":"/cache/base"}});
            let blocked = serde_json::json!({"env":{"BASH_ENV":"/evil/startup"}});
            if in_harness {
                document["harnesses"] = serde_json::json!({"pi":{"bash":blocked}});
            } else {
                document["bash"] = blocked;
            }
            let result = super::resolve_config_for_harness(
                &[tier("user", &document.to_string())],
                Some(&crate::harness::Harness::Pi),
            );
            assert!(result
                .errors
                .iter()
                .any(|error| error.contains("blocked bash.env key BASH_ENV")));
            assert_eq!(result.config.cache_dir, Some("/cache/base".into()));
            assert!(result.config.cache_config_unknown.is_some());
            assert!(result.config.bash.env.is_empty());
        }
    }

    #[test]
    fn storage_cache_dir_relative_stays_unavailable_without_redirecting() {
        let result = super::resolve_config(&[super::ConfigTier {
            tier: "user".into(),
            source: "user".into(),
            doc: r#"{"storage":{"cache_dir":{"kind":"dir","path":"relative"}}}"#.into(),
        }]);
        assert_eq!(
            result.config.cache_dir,
            Some(std::path::PathBuf::from("relative"))
        );
        assert!(result.config.cache_unavailable.is_some());
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.code == "cache_dir_unavailable"
                && warning
                    .message
                    .contains("AFT is running without its caches until it is back.")));
    }

    #[test]
    fn storage_cache_dir_expands_tilde_before_absolute_validation() {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .unwrap();
        let result = super::resolve_config(&[super::ConfigTier {
            tier: "user".into(),
            source: "user".into(),
            doc: r#"{"storage":{"cache_dir":"~/aft-cache"}}"#.into(),
        }]);
        assert_eq!(result.config.cache_dir, Some(home.join("aft-cache")));
        assert!(!result
            .warnings
            .iter()
            .any(|warning| warning.code == "cache_dir_unavailable"));
    }
    use super::*;

    #[test]
    fn harness_ignored_keys_preserve_shared_config_compatibility() {
        assert_eq!(
            harness_ignored_config_keys(Some(&Harness::Pi)),
            ["auto_update"]
        );
        assert!(harness_ignored_config_keys(Some(&Harness::Opencode)).is_empty());
        assert!(harness_ignored_config_keys(None).is_empty());
        assert!(harness_ignored_config_keys(Some(&Harness::Runner)).is_empty());
    }

    #[test]
    fn pi_ignored_keys_do_not_discard_active_harness_hardening() {
        for tier_name in ["user", "project"] {
            for ignored in [
                serde_json::json!("opaque"),
                Value::Null,
                serde_json::json!(false),
                serde_json::json!({"unexpected": true}),
            ] {
                let input = tier(
                    tier_name,
                    &serde_json::json!({"harnesses":{"pi":{
                        "auto_update": ignored,
                        "sandbox":{"profile":{"worker":"strict"}}
                    }}})
                    .to_string(),
                );
                let resolved =
                    resolve_config_for_harness(std::slice::from_ref(&input), Some(&Harness::Pi));
                assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
                assert_eq!(
                    resolved.config.sandbox.profile.worker,
                    crate::config::SandboxMode::Strict
                );
                assert!(strict_tier_error(&input, Some(&Harness::Pi)).is_none());
                assert!(!resolved
                    .warnings
                    .iter()
                    .any(|warning| warning.code == "invalid_harness_override"));
                let (raw, _) =
                    parse_tier(&input, Some(&Harness::Pi), &mut Vec::new(), &mut Vec::new())
                        .unwrap();
                assert!(raw.harnesses.unwrap()["pi"].get("auto_update").is_none());
            }
        }
    }

    #[test]
    fn pi_ignored_keys_do_not_reject_root_hardening_on_reload() {
        for tier_name in ["user", "project"] {
            for ignored in [
                serde_json::json!("opaque"),
                Value::Null,
                serde_json::json!(false),
                serde_json::json!({"unexpected": true}),
            ] {
                let input = tier(
                    tier_name,
                    &serde_json::json!({
                        "auto_update": ignored,
                        "sandbox":{"profile":{"worker":"strict"}}
                    })
                    .to_string(),
                );
                let resolved =
                    resolve_config_for_harness(std::slice::from_ref(&input), Some(&Harness::Pi));
                assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
                assert_eq!(
                    resolved.config.sandbox.profile.worker,
                    crate::config::SandboxMode::Strict
                );
                assert!(strict_tier_error(&input, Some(&Harness::Pi)).is_none());
                let (raw, _) =
                    parse_tier(&input, Some(&Harness::Pi), &mut Vec::new(), &mut Vec::new())
                        .unwrap();
                assert_eq!(raw.auto_update, None);
            }
        }
    }

    #[test]
    fn opencode_owned_auto_update_remains_security_validated() {
        let valid = tier("user", r#"{"auto_update":false}"#);
        let (raw, _) = parse_tier(
            &valid,
            Some(&Harness::Opencode),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(raw.auto_update, Some(false));
        for tier_name in ["user", "project"] {
            let root = tier(
                tier_name,
                r#"{"auto_update":"opaque","sandbox":{"profile":{"worker":"strict"}}}"#,
            );
            let active = tier(
                tier_name,
                r#"{"harnesses":{"opencode":{"auto_update":"opaque","sandbox":{"profile":{"worker":"strict"}}}}}"#,
            );
            assert_eq!(
                resolve_config_for_harness(&[root], Some(&Harness::Opencode)).errors,
                ["invalid_security_config:auto_update"]
            );
            assert_eq!(
                resolve_config_for_harness(&[active], Some(&Harness::Opencode)).errors,
                ["invalid_security_config:harnesses.opencode.auto_update"]
            );
        }
    }

    #[test]
    fn discarded_nonsecurity_sections_are_named_without_rejecting_valid_settings() {
        let result = resolve_config(&[tier(
            "user",
            r#"{"inspect":{"categories":{"diagnostics":"off"}},"format_on_edit":true}"#,
        )]);
        assert!(result.errors.is_empty());
        assert!(result.config.format_on_edit);
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.code == "invalid_config_section"
                && warning.message == "Discarded invalid configuration section: inspect"));
    }

    #[test]
    fn malformed_active_harness_hardening_rejects_but_inactive_blocks_stay_opaque() {
        let tier = tier(
            "user",
            r#"{"harnesses":{"opencode":{"sandbox":{"profile":{"worker":5}}},"pi":{"sandbox":{"profile":{"worker":"strict"}}}}}"#,
        );
        let rejected =
            resolve_config_for_harness(std::slice::from_ref(&tier), Some(&Harness::Opencode));
        assert_eq!(
            rejected.errors,
            ["invalid_security_config:harnesses.opencode.sandbox"]
        );
        let accepted = resolve_config_for_harness(&[tier], Some(&Harness::Pi));
        assert!(accepted.errors.is_empty());
        assert_eq!(
            accepted.config.sandbox.profile.worker,
            crate::config::SandboxMode::Strict
        );
    }

    #[test]
    fn malformed_security_sections_reject_candidate_without_resetting_last_good() {
        for (key, value) in [
            ("sandbox", serde_json::json!({"profile": {"worker": 5}})),
            ("indexes", serde_json::json!({"semantic":"off"})),
            ("remote_exec", serde_json::json!({"enabled":"off"})),
            ("disabled_tools", serde_json::json!("aft_write")),
            ("file_access", serde_json::json!({"outside_project": 1})),
        ] {
            let tier = ConfigTier {
                tier: "user".into(),
                source: "malformed-security.jsonc".into(),
                doc: serde_json::json!({key:value, "format_on_edit":true}).to_string(),
            };
            let mut last_good = Config {
                file_access: crate::config::FileAccessConfig {
                    outside_project: crate::config::OutsideProject::Refuse,
                },
                ..Config::default()
            };
            let before = serde_json::to_value(&last_good).unwrap();
            let diagnostics = resolve_config_onto_with_diagnostics(&[tier], &mut last_good);
            assert_eq!(
                diagnostics.errors,
                [format!("invalid_security_config:{key}")]
            );
            assert_eq!(
                serde_json::to_value(&last_good).unwrap(),
                before,
                "rejected {key} must not reset published hardening"
            );
        }
    }

    #[test]
    fn unreadable_tier_document_does_not_silently_publish_defaults() {
        let tier = ConfigTier {
            tier: "user".into(),
            source: "broken.jsonc".into(),
            doc: "{".into(),
        };
        assert_eq!(resolve_config(&[tier]).errors, ["invalid_config_document"]);
    }

    #[test]
    fn malformed_security_root_and_active_harness_sections_fail_closed() {
        for key in [
            "file_access",
            "url_fetch_allow_private",
            "sandbox",
            "indexes",
            "index",
            "remote_exec",
            "disabled_tools",
            "bash",
            "lsp",
            "semantic",
            "search",
            "subc",
            "opencode",
            "github",
            "gh_shim",
            "auto_update",
        ] {
            let root = tier("user", &serde_json::json!({key: null}).to_string());
            assert_eq!(
                resolve_config_for_harness(&[root], Some(&Harness::Opencode)).errors,
                [format!("invalid_security_config:{key}")]
            );
            let active = tier(
                "project",
                &serde_json::json!({"harnesses": {"opencode": {key: null}}}).to_string(),
            );
            assert_eq!(
                resolve_config_for_harness(&[active], Some(&Harness::Opencode)).errors,
                [format!("invalid_security_config:harnesses.opencode.{key}")]
            );
        }
        let mixed = tier(
            "user",
            r#"{"harnesses":{"opencode":{"sandbox":{"profile":{"worker":"strict"}},"inspect":false}}}"#,
        );
        assert_eq!(
            resolve_config_for_harness(&[mixed], Some(&Harness::Opencode)).errors,
            ["invalid_security_config:harnesses.opencode"]
        );
        let pi = tier("user", r#"{"auto_update":"opaque"}"#);
        assert!(resolve_config_for_harness(&[pi], Some(&Harness::Pi))
            .errors
            .is_empty());
        for doc in ["null", "[]", "false", "1"] {
            assert_eq!(
                resolve_config(&[tier("project", doc)]).errors,
                ["invalid_config_document"]
            );
        }
    }

    #[test]
    fn project_merge_moves_owned_semantic_section_without_cloning() {
        let mut base: RawAftConfig = serde_json::from_value(serde_json::json!({
            "semantic": {"model": "owned-user-model"}
        }))
        .unwrap();
        let model_allocation = base
            .semantic
            .as_ref()
            .unwrap()
            .model
            .as_ref()
            .unwrap()
            .as_ptr();
        merge_project_config(&mut base, RawAftConfig::default());
        assert_eq!(
            base.semantic
                .as_ref()
                .unwrap()
                .model
                .as_ref()
                .unwrap()
                .as_ptr(),
            model_allocation,
            "an unspecified project override must retain the owned model allocation"
        );
    }

    #[test]
    fn lsp_idle_default_and_project_tightening() {
        let default = resolve_config(&[]).config;
        assert_eq!(default.lsp_idle_minutes, 60);
        assert!(default.lsp_idle_shutdown);
        for (user, project, minutes, shutdown, refused) in [
            (
                r#"{"idle_minutes":60}"#,
                r#"{"idle_minutes":30}"#,
                30,
                true,
                None,
            ),
            (
                r#"{"idle_minutes":30}"#,
                r#"{"idle_minutes":60}"#,
                30,
                true,
                Some("lsp.idle_minutes"),
            ),
            (
                r#"{"idle_shutdown":true}"#,
                r#"{"idle_minutes":"never"}"#,
                60,
                true,
                Some("lsp.idle_shutdown"),
            ),
            (
                r#"{"idle_minutes":30,"idle_shutdown":false}"#,
                r#"{"idle_shutdown":true}"#,
                30,
                true,
                None,
            ),
            (
                r#"{"idle_minutes":"never"}"#,
                r#"{"idle_minutes":30,"idle_shutdown":false}"#,
                30,
                false,
                None,
            ),
        ] {
            let result = resolve_config(&[
                tier("user", &format!(r#"{{"lsp":{user}}}"#)),
                tier("project", &format!(r#"{{"lsp":{project}}}"#)),
            ]);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.config.lsp_idle_minutes, minutes);
            assert_eq!(result.config.lsp_idle_shutdown, shutdown);
            assert_eq!(drop_keys(&result).first().map(String::as_str), refused);
        }
    }

    #[test]
    fn settings_shapes_preserve_legacy_true_in_harness_and_reject_explicit_null() {
        let harness = resolve_config_for_harness(
            &[tier(
                "user",
                r#"{"bash":{"enabled":false,"rewrite":false,"compress":false,"background":false},"harnesses":{"pi":{"bash":true}}}"#,
            )],
            Some(&Harness::Pi),
        );
        assert!(harness.errors.is_empty());
        assert!(harness.config.bash.enabled);
        assert!(harness.config.experimental_bash_rewrite);
        assert!(harness.config.experimental_bash_compress);
        assert!(harness.config.experimental_bash_background);

        for (document, path) in [
            (r#"{"lsp":{"idle_minutes":null}}"#, "lsp.idle_minutes"),
            (r#"{"lsp":{"idle_shutdown":null}}"#, "lsp.idle_shutdown"),
            (
                r#"{"bash":{"memory_limit_mib":null}}"#,
                "bash.memory_limit_mib",
            ),
            (
                r#"{"lsp":{"servers":{"rust":{"initialization_options":null}}}}"#,
                "lsp.servers.rust.initialization_options",
            ),
            (
                r#"{"inspect":{"duplicates":{"expected_mirrors":null}}}"#,
                "inspect.duplicates.expected_mirrors",
            ),
            (
                r#"{"harnesses":{"pi":{"format_on_edit":null}}}"#,
                "harnesses.pi.format_on_edit",
            ),
        ] {
            let candidate = tier("user", document);
            let expected = format!("invalid_config_null:{path}");
            assert_eq!(
                strict_tier_error(&candidate, Some(&Harness::Pi)),
                Some(expected.clone())
            );
            assert_eq!(
                resolve_config_for_harness(&[candidate], Some(&Harness::Pi)).errors,
                [expected]
            );
        }
        let opt_out = resolve_config(&[tier("user", r#"{"storage":{"cache_dir":null}}"#)]);
        assert!(opt_out.errors.is_empty());
        assert!(opt_out.config.cache_dir_opt_out);
    }

    #[test]
    fn worker_rust_analyzers_default_and_project_only_tightens() {
        let default = resolve_config(&[]).config;
        assert_eq!(default.lsp_worker_rust_analyzers, 2);
        assert_eq!(default.lsp_user_worker_rust_analyzers, Some(2));

        let user = tier("user", r#"{"lsp":{"worker_rust_analyzers":3}}"#);
        for (project, expected, dropped) in [(4, 3, true), (1, 1, false), (0, 0, false)] {
            let resolved = resolve_config(&[
                user.clone(),
                tier(
                    "project",
                    &format!(r#"{{"lsp":{{"worker_rust_analyzers":{project}}}}}"#),
                ),
            ]);
            assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
            assert_eq!(resolved.config.lsp_worker_rust_analyzers, expected);
            assert_eq!(resolved.config.lsp_user_worker_rust_analyzers, Some(3));
            assert_eq!(
                drop_keys(&resolved).contains(&"lsp.worker_rust_analyzers".to_owned()),
                dropped
            );
        }
        let resolved = resolve_config(&[tier("project", r#"{"lsp":{"worker_rust_analyzers":3}}"#)]);
        assert_eq!(resolved.config.lsp_worker_rust_analyzers, 2);
        assert!(drop_keys(&resolved).contains(&"lsp.worker_rust_analyzers".to_owned()));
        for invalid in ["-1", "1.5", "\"3\""] {
            let resolved = resolve_config(&[tier(
                "user",
                &format!(r#"{{"lsp":{{"worker_rust_analyzers":{invalid}}}}}"#),
            )]);
            assert!(!resolved.errors.is_empty(), "accepted {invalid}");
        }
    }

    #[test]
    fn lsp_max_servers_defaults_and_project_can_only_lower() {
        assert_eq!(resolve_config(&[]).config.lsp_max_servers, 8);
        for (user, project, expected, refused) in [
            (8, 3, 3, false),
            (3, 8, 3, true),
            (8, 0, 0, false),
            (16, 12, 12, false),
        ] {
            let result = resolve_config(&[
                tier("user", &format!(r#"{{"lsp":{{"max_servers":{user}}}}}"#)),
                tier(
                    "project",
                    &format!(r#"{{"lsp":{{"max_servers":{project}}}}}"#),
                ),
            ]);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.config.lsp_max_servers, expected);
            assert_eq!(result.config.lsp_user_max_servers, Some(user));
            assert_eq!(
                drop_keys(&result).contains(&"lsp.max_servers".to_string()),
                refused
            );
        }
        let result = resolve_config(&[tier("project", r#"{"lsp":{"max_servers":23}}"#)]);
        assert_eq!(result.config.lsp_max_servers, 8);
        assert!(drop_keys(&result).contains(&"lsp.max_servers".to_string()));
    }

    #[test]
    fn inspect_categories_project_can_only_disable() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"inspect":{"categories":{"dead_code":false,"todos":true}}}"#,
            ),
            tier(
                "project",
                r#"{"inspect":{"categories":{"dead_code":true,"todos":false}}}"#,
            ),
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let config = serde_json::to_value(&result.config).unwrap();
        assert_eq!(config["inspect"]["categories"]["dead_code"], false);
        assert_eq!(config["inspect"]["categories"]["todos"], false);
        assert_eq!(config["inspect"]["categories"]["diagnostics"], true);
        assert!(drop_keys(&result).contains(&"inspect.categories.dead_code".to_string()));
    }

    /// One document per refused retired name, with the name the
    /// refusal reports. Every entry of `REFUSED_RETIRED_PATHS` and every
    /// prefixed tool name appears.
    fn refused_retired_documents() -> Vec<(&'static str, Value)> {
        let mut documents = vec![
            (
                "sandbox.enabled",
                serde_json::json!({"sandbox": {"enabled": true}}),
            ),
            (
                "tool_surface",
                serde_json::json!({"tool_surface": "minimal"}),
            ),
            (
                "hoist_builtin_tools",
                serde_json::json!({"hoist_builtin_tools": false}),
            ),
            ("enabled", serde_json::json!({"enabled": false})),
            ("search_index", serde_json::json!({"search_index": false})),
            (
                "experimental_search_index",
                serde_json::json!({"experimental_search_index": false}),
            ),
            (
                "semantic_search",
                serde_json::json!({"semantic_search": false}),
            ),
            (
                "experimental_semantic_search",
                serde_json::json!({"experimental_semantic_search": false}),
            ),
            (
                "callgraph_store",
                serde_json::json!({"callgraph_store": false}),
            ),
            (
                "github.enabled",
                serde_json::json!({"github": {"enabled": false}}),
            ),
            ("gh_read", serde_json::json!({"gh_read": {"enabled": true}})),
            (
                "gh_shim.enabled",
                serde_json::json!({"gh_shim": {"enabled": false, "binary_path": "/opt/aft/bin/aft"}}),
            ),
            (
                "experimental_lsp_ty",
                serde_json::json!({"experimental_lsp_ty": true}),
            ),
            (
                "experimental_bash_rewrite",
                serde_json::json!({"experimental_bash_rewrite": true}),
            ),
            (
                "experimental_bash_compress",
                serde_json::json!({"experimental_bash_compress": true}),
            ),
            (
                "experimental_bash_background",
                serde_json::json!({"experimental_bash_background": true}),
            ),
            (
                "experimental.bash",
                serde_json::json!({"experimental": {"bash": {"background": true}}}),
            ),
            (
                "experimental.bash",
                serde_json::json!({"experimental": {"bash": {"long_running_reminder_interval_ms": 5000}}}),
            ),
            (
                "idle.lsp_ttl_minutes",
                serde_json::json!({"idle": {"lsp_ttl_minutes": 10}}),
            ),
            (
                "inspect.tier2_soft_deadline_ms",
                serde_json::json!({"inspect": {"tier2_soft_deadline_ms": 50}}),
            ),
            (
                "inspect.max_drill_down_items",
                serde_json::json!({"inspect": {"max_drill_down_items": 20}}),
            ),
            (
                "views.enabled",
                serde_json::json!({"views": {"enabled": true}}),
            ),
            (
                "views.callgraph_copies",
                serde_json::json!({"views": {"callgraph_copies": 2}}),
            ),
            (
                "worktree.ram_overlay",
                serde_json::json!({"worktree": {"ram_overlay": false}}),
            ),
            (
                "restrict_to_project_root",
                serde_json::json!({"restrict_to_project_root": true}),
            ),
        ];
        for (alias, _) in feature_config::LEGACY_TOOL_ALIASES {
            documents.push((alias, serde_json::json!({"disabled_tools": [alias]})));
        }
        documents
    }

    /// A refused retired name produces `removed_config_key`
    /// in the user config, also inside a harness block, and `doctor --fix`
    /// rewrites the file into one that loads. A project config with the same
    /// name loads, with the name translated exactly as `doctor --fix` would
    /// rewrite it.
    #[test]
    fn refused_retired_user_keys_are_refused_and_doctor_fix_repairs_them() {
        let documents = refused_retired_documents();
        let listed: std::collections::BTreeSet<&str> =
            documents.iter().map(|(name, _)| *name).collect();
        for path in feature_config::REFUSED_RETIRED_PATHS {
            assert!(listed.contains(path), "{path} has no refusal case");
        }
        for (name, document) in documents {
            for (prefix, document) in [
                ("", document.clone()),
                (
                    "harnesses.pi.",
                    serde_json::json!({"harnesses": {"pi": document}}),
                ),
            ] {
                let text = document.to_string();
                for tier_name in ["user", "project"] {
                    let resolved =
                        resolve_config_for_harness(&[tier(tier_name, &text)], Some(&Harness::Pi));
                    if tier_name == "user" {
                        let note = if name == "restrict_to_project_root" {
                            feature_config::RETIRED_OUTSIDE_PROJECT_NOTE
                        } else {
                            "run ck doctor"
                        };
                        assert_eq!(
                            resolved.errors,
                            [format!("removed_config_key:{prefix}{name}; {note}")],
                            "{tier_name}: {text}"
                        );
                        assert!(
                            strict_tier_error(&tier(tier_name, &text), Some(&Harness::Pi))
                                .is_some_and(|error| error.contains("removed_config_key:")),
                            "{tier_name}: {text}"
                        );
                    } else {
                        assert!(
                            resolved.errors.is_empty(),
                            "a project config loads: {text}: {:?}",
                            resolved.errors
                        );
                        assert_eq!(
                            strict_tier_error(&tier(tier_name, &text), Some(&Harness::Pi)),
                            None,
                            "{tier_name}: {text}"
                        );
                    }

                    let fix_tier = if tier_name == "user" {
                        crate::config_fix::FixTier::User
                    } else {
                        crate::config_fix::FixTier::Project
                    };
                    let fixed = crate::config_fix::migrate_config_text(&text, fix_tier)
                        .expect("doctor --fix rewrites the file");
                    assert!(fixed.changed, "{tier_name}: {text}");
                    let repaired = resolve_config_for_harness(
                        &[tier(tier_name, &fixed.text)],
                        Some(&Harness::Pi),
                    );
                    assert!(
                        repaired.errors.is_empty(),
                        "{tier_name}: {text} -> {}: {:?}",
                        fixed.text,
                        repaired.errors
                    );
                    if tier_name == "project" {
                        // The loaded project config means what the rewritten
                        // file means.
                        assert_eq!(
                            serde_json::to_value(&resolved.config).unwrap(),
                            serde_json::to_value(&repaired.config).unwrap(),
                            "{text} -> {}",
                            fixed.text
                        );
                    }
                }
            }
        }
    }

    /// `doctor --fix` keeps what a refused name meant: the replacement keys
    /// carry its value.
    #[test]
    fn doctor_fix_carries_refused_values_to_their_replacements() {
        let fixed = |text: &str| {
            let text =
                crate::config_fix::migrate_config_text(text, crate::config_fix::FixTier::User)
                    .unwrap()
                    .text;
            let result = resolve_config(&[tier("user", &text)]);
            assert!(result.errors.is_empty(), "{text}: {:?}", result.errors);
            result.config
        };
        let minutes =
            |config: &Config| serde_json::to_value(config).unwrap()["lsp_idle_minutes"].clone();
        assert_eq!(minutes(&fixed(r#"{"idle":{"lsp_ttl_minutes":10}}"#)), 10);
        assert!(!fixed(r#"{"search_index":false}"#).indexes.trigram);
        let reminder =
            fixed(r#"{"experimental":{"bash":{"long_running_reminder_interval_ms":5000}}}"#);
        assert_eq!(reminder.bash_long_running_reminder_interval_ms, 5000);
        assert!(
            reminder.experimental_bash_rewrite,
            "the flags keep their defaults"
        );
        let background = fixed(r#"{"experimental":{"bash":{"background":true}}}"#);
        assert!(background.experimental_bash_background);
        assert!(!background.experimental_bash_rewrite);
        assert!(!background.experimental_bash_compress);
        let disabled = fixed(r#"{"disabled_tools":["aft_read"]}"#);
        assert_eq!(disabled.disabled_tools, ["read"]);
    }

    /// At 0.64, names retired in 0.63 or 0.64 still load in either tier: AFT
    /// translates them in memory and says so in a notice.
    #[test]
    fn names_retired_in_the_last_two_releases_still_translate() {
        let _release = feature_config::override_running_release_for_test((0, 64));
        for tier_name in ["user", "project"] {
            let hang = resolve_config(&[tier(tier_name, r#"{"bridge":{"hang_threshold":2}}"#)]);
            assert!(hang.errors.is_empty(), "{tier_name}: {:?}", hang.errors);
            let checkout =
                resolve_config(&[tier(tier_name, r#"{"views":{"idle_checkout_hours":72}}"#)]);
            assert!(
                checkout.errors.is_empty(),
                "{tier_name}: {:?}",
                checkout.errors
            );
            assert_eq!(checkout.config.idle.checkout_hours, 72);
        }
    }

    #[test]
    fn config_vault_keys_are_user_only_on_the_stack() {
        let user = tier(
            "user",
            r#"{
            "semantic": {"api_key": "{vault:apikey:embed}"},
            "search": {"rerank": {"api_key": "{vault:apikey:rerank}"}}
        }"#,
        );
        let project = tier(
            "project",
            r#"{
            "semantic": {"api_key": "{vault:apikey:project}"},
            "search": {"rerank": {"api_key": "untrusted-literal"}}
        }"#,
        );
        let resolved = resolve_config_for_mode(&[user, project], None, ConfigMode::Subc(None));
        assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
        let semantic = resolved.config.semantic.api_key.unwrap();
        let rerank = resolved.config.search.rerank.unwrap().api_key.unwrap();
        assert_eq!(semantic.vault().unwrap().credential_id(), "apikey:embed");
        assert_eq!(rerank.vault().unwrap().credential_id(), "apikey:rerank");
        for key in ["semantic.api_key", "search.rerank.api_key"] {
            assert!(resolved.dropped.iter().any(|drop| drop.key == key));
        }
    }

    #[test]
    fn config_vault_key_diagnostics_refuse_literals_and_explain_the_mode() {
        let literal = tier(
            "user",
            r#"{
            "semantic": {"api_key": "literal-must-not-leak"},
            "search": {"rerank": {"api_key": "other-literal-must-not-leak"}}
        }"#,
        );
        let rejected = resolve_config_for_mode(&[literal], None, ConfigMode::Subc(None));
        assert_eq!(rejected.errors, [
            "semantic.api_key: use a {vault:<credential id>} reference, not a literal API key",
            "search.rerank.api_key: use a {vault:<credential id>} reference, not a literal API key",
        ]);

        let reference = tier(
            "user",
            r#"{
            "semantic": {"api_key": "{vault:apikey:embed}"},
            "search": {"rerank": {"api_key": "{vault:apikey:rerank}"}}
        }"#,
        );
        let for_maintenance =
            resolve_config_for_maintenance(std::slice::from_ref(&reference), None);
        assert!(for_maintenance.errors.is_empty());
        assert!(for_maintenance.config.semantic.api_key.is_some());
        assert_eq!(resolve_config(&[reference]).errors, [
            "semantic.api_key: a {vault:<credential id>} reference needs the CortexKit stack",
            "search.rerank.api_key: a {vault:<credential id>} reference needs the CortexKit stack",
        ]);

        let env = tier(
            "user",
            r#"{
            "semantic": {"api_key": "{env:EMBED_ENV}"},
            "search": {"rerank": {"api_key": "{env:RERANK_ENV}"}}
        }"#,
        );
        assert!(resolve_config(std::slice::from_ref(&env)).errors.is_empty());
        let stack = resolve_config_for_mode(&[env], None, ConfigMode::Subc(None));
        assert_eq!(stack.errors, [
            "semantic.api_key: use a {vault:<credential id>} reference, not a literal API key",
            "search.rerank.api_key: use a {vault:<credential id>} reference, not a literal API key",
        ]);
        assert!(
            stack.warnings.is_empty(),
            "daemon must not look up refused keys"
        );
    }

    fn tier(tier: &str, doc: &str) -> ConfigTier {
        ConfigTier {
            tier: tier.to_string(),
            source: format!("/tmp/{tier}/aft.jsonc"),
            doc: doc.to_string(),
        }
    }

    fn drop_keys(result: &ResolveResult) -> Vec<String> {
        result
            .dropped
            .iter()
            .map(|dropped| dropped.key.clone())
            .collect()
    }

    /// The project tier may switch a user-enabled reranker off.
    #[test]
    fn a_project_may_turn_rerank_off() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"search": {"rerank": {"backend": "onnx", "model": "bge-reranker-base", "top_n": 15}}}"#,
            ),
            tier("project", r#"{"search": {"rerank": {"backend": "off"}}}"#),
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(drop_keys(&result).is_empty(), "{:?}", result.dropped);
        let rerank = result.config.search.rerank.expect("rerank block");
        assert_eq!(rerank.backend, Some(RerankBackendKind::Off));
        // The user's other settings stay as they were.
        assert_eq!(rerank.model.as_deref(), Some("bge-reranker-base"));
        assert_eq!(rerank.top_n, Some(15));
    }

    /// Every other project-tier rerank value is dropped and reported, and the
    /// user's values (or their absence) stand.
    #[test]
    fn config_project_rerank_overrides_other_than_off_are_dropped_and_reported() {
        let project = r#"{"search": {"rerank": {
            "backend": "remote",
            "model": "evil-model",
            "endpoint": "{env:AFT_CONFIG_PROJECT_URL}",
            "api_key": "{env:AFT_CONFIG_PROJECT_KEY}",
            "top_n": 200,
            "timeout_ms": 60000
        }}}"#;
        for user in [
            None,
            Some(r#"{"search": {"rerank": {"backend": "onnx", "timeout_ms": 800}}}"#),
        ] {
            let mut tiers = Vec::new();
            if let Some(user) = user {
                tiers.push(tier("user", user));
            }
            tiers.push(tier("project", project));
            let result = resolve_config(&tiers);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert!(
                result.warnings.is_empty(),
                "project must not read the environment"
            );
            assert_eq!(
                drop_keys(&result),
                [
                    "search.rerank.api_key",
                    "search.rerank.backend",
                    "search.rerank.model",
                    "search.rerank.endpoint",
                    "search.rerank.top_n",
                    "search.rerank.timeout_ms",
                ]
            );
            assert!(result.dropped.iter().all(|dropped| dropped.reason
                == if dropped.key == "search.rerank.api_key" {
                    USER_ONLY_REASON
                } else {
                    RERANK_PROJECT_REASON
                }
                && dropped.tier == "project"));
            match user {
                None => assert_eq!(result.config.search, SearchConfig::default()),
                Some(_) => assert_eq!(
                    result.config.search.rerank,
                    Some(RerankConfig {
                        backend: Some(RerankBackendKind::Onnx),
                        timeout_ms: Some(800),
                        ..RerankConfig::default()
                    })
                ),
            }
        }
    }

    /// A project harness block is still project tier: it cannot enable rerank.
    #[test]
    fn a_project_harness_block_cannot_enable_rerank() {
        let result = resolve_config_for_harness(
            &[tier(
                "project",
                r#"{"harnesses": {"opencode": {"search": {"rerank": {"backend": "onnx"}}}}}"#,
            )],
            Some(&Harness::Opencode),
        );
        assert_eq!(drop_keys(&result), ["search.rerank.backend"]);
        assert_eq!(result.config.search, SearchConfig::default());
    }

    #[test]
    fn a_superseded_legacy_note_is_logged_once_per_file_and_text() {
        let source = "/tmp/superseded-note-test/aft.jsonc";
        assert!(first_superseded_note(source, "base", "note"));
        assert!(!first_superseded_note(source, "base", "note"));
        assert!(first_superseded_note(source, "base", "changed note"));
        assert!(first_superseded_note(
            "/tmp/other/aft.jsonc",
            "base",
            "note"
        ));
    }

    /// A project's former registration gates (`backup.enabled: false`,
    /// `bash: false`) never bring back the move/delete default the user
    /// switched off with an explicit empty list.
    #[test]
    fn project_legacy_keys_do_not_reapply_the_default_disables() {
        for project in [r#"{"backup": {"enabled": false}}"#, r#"{"bash": false}"#] {
            let result = resolve_config_for_harness(
                &[
                    tier("user", r#"{"disabled_tools": []}"#),
                    tier("project", project),
                ],
                None,
            );
            assert!(result.errors.is_empty());
            for kept in ["aft_move", "aft_delete"] {
                assert!(
                    !result.config.disabled_tools.iter().any(|name| name == kept),
                    "{project}: {kept}"
                );
            }
        }
    }

    /// Security invariant (Oracle drift decision): nested objects are non-strict
    /// (match TS z.object — unknown nested keys are stripped, object survives),
    /// but the TOP-LEVEL RawAftConfig stays strict. A privileged process-state
    /// field is top-level, so a project tier trying to smuggle one still hits the
    /// strict top-level → that tier fails full parse, and partial-parse drops the
    /// unknown key. It can NEVER reach Config.
    #[test]
    fn nested_unknown_keys_are_stripped_but_top_level_privileged_keys_cannot_smuggle() {
        // Nested unknown key: stripped, object survives, and the bash object
        // resolves as enabled. The point: the unknown key did not fail the
        // parse — the object survived and resolved.
        let nested = resolve_config(&[tier(
            "user",
            r#"{ "disabled_tools": [], "bash": { "unknown_key": true } }"#,
        )]);
        assert!(nested.config.experimental_bash_rewrite);
        assert!(nested.config.experimental_bash_compress);
        assert!(nested.config.experimental_bash_background);

        // Top-level privileged process-state field (storage_dir) from a PROJECT
        // tier: not in RawAftConfig → full parse fails → partial-parse drops it.
        // It must never appear in Config (Config keeps its default storage_dir).
        let smuggle = resolve_config(&[
            tier("user", r#"{ "indexes": { "trigram": true } }"#),
            tier(
                "project",
                r#"{ "storage_dir": "/tmp/evil", "bash_permissions": true, "indexes": { "trigram": false } }"#,
            ),
        ]);
        // The valid project index setting still applies via partial parsing.
        assert!(!smuggle.config.indexes.trigram);
        // The smuggled process-state fields never reach Config.
        assert!(smuggle.config.storage_dir.is_none());
        assert!(!smuggle.config.bash_permissions);
    }

    #[test]
    fn config_resolve_empty_tiers_applies_bash_surface_default() {
        // No config file ⇒ empty config object, which still flows through the
        // resolver and picks up the bash surface default (recommended ⇒ on),
        // matching the TS pipeline (golden fixture `empty`). NOT Config::default()
        // — that would leave bash off, diverging from TS.
        let result = resolve_config(&[]);
        let default_config = Config::default();

        assert!(result.dropped.is_empty());
        // Non-bash fields stay at runtime default.
        assert_eq!(result.config.format_on_edit, default_config.format_on_edit);
        assert_eq!(result.config.indexes, default_config.indexes);
        assert_eq!(result.config.disabled_tools, ["aft_delete", "aft_move"]);
        assert_eq!(result.config.semantic, default_config.semantic);
        assert_eq!(
            result.config.inspect.enabled,
            default_config.inspect.enabled
        );
        assert_eq!(result.config.lsp_servers.len(), 0);
        // Bash surface default: recommended ⇒ rewrite/compress/background all on.
        assert!(result.config.experimental_bash_rewrite);
        assert!(result.config.experimental_bash_compress);
        assert!(result.config.experimental_bash_background);
    }

    #[test]
    fn bash_watch_sync_max_defaults_clamps_and_warns() {
        let default_result = resolve_config(&[]);
        assert_eq!(
            default_result.config.bash.watch_sync_max_ms,
            DEFAULT_BASH_WATCH_SYNC_MAX_MS
        );
        assert!(default_result
            .warnings
            .iter()
            .all(|warning| warning.key != "bash.watch_sync_max_ms"));

        let clamped = resolve_config(&[tier("user", r#"{ "bash": { "watch_sync_max_ms": 5 } }"#)]);
        assert_eq!(
            clamped.config.bash.watch_sync_max_ms,
            MIN_BASH_WATCH_SYNC_MAX_MS
        );
        assert!(clamped.warnings.iter().any(|warning| {
            warning.code == "clamped_bash_watch_sync_max_ms"
                && warning.key == "bash.watch_sync_max_ms"
                && warning.value == "5"
        }));

        let project_override = resolve_config(&[
            tier("user", r#"{ "bash": { "watch_sync_max_ms": 120000 } }"#),
            tier("project", r#"{ "bash": { "watch_sync_max_ms": 1800000 } }"#),
        ]);
        assert_eq!(
            project_override.config.bash.watch_sync_max_ms,
            MAX_BASH_WATCH_SYNC_MAX_MS
        );
    }

    /// `bash.worker_wait_max_ms` defaults to 30 minutes, a project may set it
    /// (it only changes how long a worker waits), and a value below the
    /// one-minute minimum is rejected instead of clamped. An invalid bash block
    /// can discard permission/scope settings, so initial load and live reload
    /// both refuse the candidate rather than applying neighboring settings.
    #[test]
    fn bash_worker_wait_max_defaults_accepts_project_and_rejects_below_minimum() {
        assert_eq!(
            resolve_config(&[]).config.bash.worker_wait_max_ms,
            DEFAULT_BASH_WORKER_WAIT_MAX_MS
        );

        let project_override = resolve_config(&[
            tier("user", r#"{ "bash": { "worker_wait_max_ms": 600000 } }"#),
            tier("project", r#"{ "bash": { "worker_wait_max_ms": 120000 } }"#),
        ]);
        assert!(project_override.errors.is_empty());
        assert_eq!(project_override.config.bash.worker_wait_max_ms, 120_000);
        assert!(project_override
            .dropped
            .iter()
            .all(|drop| !drop.key.contains("worker_wait_max_ms")));

        let below = tier(
            "user",
            r#"{ "format_on_edit": false, "bash": { "compress": false, "worker_wait_max_ms": 59999 } }"#,
        );
        let error = strict_tier_error(&below, None).expect("below-minimum value is an error");
        assert!(
            error.contains("bash.worker_wait_max_ms must be at least 60000"),
            "{error}"
        );
        let resolved = resolve_config(&[below]);
        assert_eq!(resolved.errors, ["invalid_security_config:bash"]);

        let minimum = resolve_config(&[tier(
            "user",
            &format!(r#"{{ "bash": {{ "worker_wait_max_ms": {MIN_BASH_WORKER_WAIT_MAX_MS} }} }}"#),
        )]);
        assert_eq!(
            minimum.config.bash.worker_wait_max_ms,
            MIN_BASH_WORKER_WAIT_MAX_MS
        );
    }

    #[test]
    fn bash_env_keeps_user_and_project_maps_apart() {
        // A project's values are no longer dropped: they are validated and
        // carried in `project_env`, which `commands/bash.rs` applies only while
        // the project root is trusted.
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"bash":{"env":{"TZ":"UTC","SOME_USER_ENV":"from-user"}}}"#,
            ),
            tier(
                "project",
                r#"{"bash":{"env":{"TZ":"Mars","SOME_PROJECT_ENV":"from-project"}}}"#,
            ),
        ]);

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.bash.env.get("TZ").map(String::as_str),
            Some("UTC")
        );
        assert_eq!(
            result
                .config
                .bash
                .env
                .get("SOME_USER_ENV")
                .map(String::as_str),
            Some("from-user")
        );
        assert!(!result.config.bash.env.contains_key("SOME_PROJECT_ENV"));
        assert_eq!(
            result.config.bash.project_env.get("TZ").map(String::as_str),
            Some("Mars")
        );
        assert_eq!(
            result
                .config
                .bash
                .project_env
                .get("SOME_PROJECT_ENV")
                .map(String::as_str),
            Some("from-project")
        );
        assert!(!result.dropped.iter().any(|drop| drop.key == "bash.env"));
    }

    #[test]
    fn bash_env_harness_block_merges_names_into_the_base_map() {
        // A harness block adds or replaces single names; it no longer replaces
        // the whole map, which used to drop every base name silently.
        let result = resolve_config_for_harness(
            &[tier(
                "user",
                r#"{
                  "bash": { "env": { "BASE_NAME": "base", "SHARED_NAME": "base" } },
                  "harnesses": { "opencode": { "bash": { "env": { "HARNESS_NAME": "harness", "SHARED_NAME": "harness" } } } }
                }"#,
            )],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let env = &result.config.bash.env;
        assert_eq!(env.get("BASE_NAME").map(String::as_str), Some("base"));
        assert_eq!(env.get("HARNESS_NAME").map(String::as_str), Some("harness"));
        assert_eq!(env.get("SHARED_NAME").map(String::as_str), Some("harness"));
    }

    #[test]
    fn bash_runon_env_is_user_only() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"bash":{"env":{"TZ":"UTC"},"runon_env":["TZ"]}}"#,
            ),
            tier(
                "project",
                r#"{"bash":{"env":{"IBToolNeverDeque":"1"},"runon_env":["IBToolNeverDeque"]}}"#,
            ),
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.bash.runon_env, ["TZ"]);
        assert!(
            result
                .dropped
                .iter()
                .any(|drop| drop.key == "bash.runon_env"),
            "{:?}",
            result.dropped
        );
    }

    #[test]
    fn shell_env_provider_is_off_by_default_and_user_only() {
        assert!(resolve_config(&[]).config.shell.env_provider.is_none());
        let result = resolve_config(&[
            tier("user", r#"{"shell":{"env_provider":{"kind":"mise"}}}"#),
            tier(
                "project",
                r#"{"shell":{"env_provider":{"kind":"custom","command":["hostile"]}}}"#,
            ),
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let provider = result.config.shell.env_provider.unwrap();
        assert_eq!(provider.kind, crate::config::ShellEnvProviderKind::Mise);
        assert_eq!(provider.timeout_ms, 2000);
        assert_eq!(provider.argv(), ["mise", "env", "--json"]);
        assert!(result
            .dropped
            .iter()
            .any(|drop| drop.key == "shell.env_provider"));
        let project = resolve_config(&[tier(
            "project",
            r#"{"shell":{"env_provider":{"kind":"mise"}}}"#,
        )]);
        assert!(project.config.shell.env_provider.is_none());
    }

    #[test]
    fn shell_env_provider_validates_command_timeout_and_platform() {
        for kind in ["mise", "direnv"] {
            let result = resolve_config(&[tier(
                "user",
                &format!(
                    r#"{{"shell":{{"env_provider":{{"kind":"{kind}","watch":["ignored.env"]}}}}}}"#
                ),
            )]);
            assert_eq!(
                result.errors,
                ["invalid_security_config:shell.env_provider.watch"]
            );
        }
        for provider in [
            r#"{"kind":"custom"}"#,
            r#"{"kind":"mise","timeout_ms":99}"#,
            r#"{"kind":"mise","timeout_ms":10001}"#,
            r#"{"kind":"custom","command":[]}"#,
        ] {
            let result = resolve_config(&[tier(
                "user",
                &format!(r#"{{"shell":{{"env_provider":{provider}}}}}"#),
            )]);
            assert!(!result.errors.is_empty(), "{provider}");
        }
        let direnv = resolve_config(&[tier(
            "user",
            r#"{"shell":{"env_provider":{"kind":"direnv"}}}"#,
        )]);
        if cfg!(windows) {
            assert!(direnv
                .errors
                .iter()
                .any(|error| error.contains("direnv is not supported on Windows")));
        } else {
            assert!(direnv.errors.is_empty(), "{:?}", direnv.errors);
            assert_eq!(
                direnv.config.shell.env_provider.unwrap().argv(),
                ["direnv", "export", "json"]
            );
        }
    }

    #[test]
    fn bash_env_null_value_rejects_the_candidate() {
        let project = tier("project", r#"{"bash":{"env":{"TZ":null}}}"#);
        let result = resolve_config(std::slice::from_ref(&project));
        assert_eq!(result.errors, ["invalid_security_config:bash"]);
        let strict = strict_tier_error(&project, None).unwrap_or_default();
        assert_eq!(strict, "invalid_config_null:bash.env.TZ");
    }

    /// One representative name per refused group, at each tier and each place
    /// a tier can write it. The expectation is a rejected candidate whose error
    /// names the key.
    #[test]
    fn refused_bash_env_names_reject_the_candidate_at_every_tier() {
        // (name, refused at user tier, refused at project tier)
        let cases: &[(&str, bool, bool)] = &[
            ("PATH", true, true),
            ("LD_PRELOAD", true, true),
            ("path", true, true),
            ("HOME", true, true),
            ("XDG_CONFIG_HOME", true, true),
            ("NODE_PATH", true, true),
            ("Git_Config_Count", true, true),
            ("GIT_DIR", true, true),
            ("aft_x", true, true),
            ("SUBC_X", true, true),
            ("SCCACHE_DIR", true, true),
            ("RUST_TEST_THREADS", true, true),
            ("NEXTEST_TEST_THREADS", true, true),
            ("RUSTC_WRAPPER", true, true),
            ("AFT_INTERNAL_LINUX_SCOPE", true, true),
            // Project-tier-only: the user's own file may set them.
            ("API_KEY", false, true),
            ("NPM_TOKEN", false, true),
            ("AWS_PROFILE", false, true),
            ("GH_HOST", false, true),
            ("SSH_AUTH_SOCK", false, true),
            ("HTTPS_PROXY", false, true),
            ("NODE_EXTRA_CA_CERTS", false, true),
        ];

        for (name, refused_user, refused_project) in cases {
            for in_harness in [false, true] {
                let doc = |name: &str| {
                    let env = format!(r#""env": {{ "{name}": "value" }}"#);
                    if in_harness {
                        format!(r#"{{ "harnesses": {{ "opencode": {{ "bash": {{ {env} }} }} }} }}"#)
                    } else {
                        format!(r#"{{ "bash": {{ {env} }} }}"#)
                    }
                };
                for (tier_name, refused) in [("user", *refused_user), ("project", *refused_project)]
                {
                    let config_tier = tier(tier_name, &doc(name));
                    let result = resolve_config_for_harness(
                        std::slice::from_ref(&config_tier),
                        Some(&Harness::Opencode),
                    );
                    let where_set = if in_harness {
                        " in harnesses.opencode"
                    } else {
                        ""
                    };
                    if refused {
                        assert_eq!(
                            result.errors.len(),
                            1,
                            "{tier_name} {name}{where_set}: {:?}",
                            result.errors
                        );
                        let error = &result.errors[0];
                        // Whichever block carried the name, the error names it.
                        assert!(
                            error.contains(&format!("key {name}")),
                            "{tier_name} {name}{where_set}: {error}"
                        );
                        let strict = strict_tier_error(&config_tier, Some(&Harness::Opencode))
                            .unwrap_or_default();
                        if in_harness {
                            assert!(strict.contains("in harnesses.opencode"), "{strict}");
                        } else {
                            assert!(strict.contains(&format!("key {name}")), "{strict}");
                        }
                    } else {
                        assert!(
                            result.errors.is_empty(),
                            "{tier_name} {name}{where_set} must be accepted: {:?}",
                            result.errors
                        );
                        let kept = match tier_name {
                            "user" => result.config.bash.env.contains_key(*name),
                            _ => result.config.bash.project_env.contains_key(*name),
                        };
                        assert!(kept, "{tier_name} {name}{where_set} must be kept");
                    }
                }
            }
        }
    }

    #[test]
    fn refused_project_bash_env_name_rejects_even_though_the_project_is_untrusted() {
        // Validation is trust-blind: a bad commit fails for its author at once
        // rather than on the first machine that trusts it.
        let result = resolve_config(&[
            tier("user", "{}"),
            tier("project", r#"{"bash":{"env":{"API_KEY":"x"}}}"#),
        ]);
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(result.errors[0].contains("API_KEY"), "{:?}", result.errors);
    }

    #[test]
    fn bash_env_names_differing_only_by_case_in_one_tier_are_not_tested_here() {
        // Two names that differ only by case collapse into one on Windows, so
        // the maps are keyed by name; this test pins that a single name is
        // still reported once rather than as a duplicate.
        let result = resolve_config(&[tier("user", r#"{"bash":{"env":{"TZ":"UTC"}}}"#)]);
        assert_eq!(result.config.bash.env.len(), 1);
        assert!(result.config.bash.project_env.is_empty());
    }

    #[test]
    fn bash_env_rejects_preexec_hijack_keys_at_config_load() {
        let user = tier(
            "user",
            r#"{"bash":{"env":{"NODE_OPTIONS":"--require evil"}}}"#,
        );
        let result = resolve_config(std::slice::from_ref(&user));
        let error = result.errors.join(" ");
        assert!(error.contains("bash.env"), "{error}");
        assert!(error.contains("NODE_OPTIONS"), "{error}");
        assert!(error.contains("blocked"), "{error}");
        let strict_error = strict_tier_error(&user, None).unwrap_or_default();
        assert!(strict_error.contains("NODE_OPTIONS"), "{strict_error}");
    }

    #[test]
    fn config_resolve_user_only_config_applies_fields() {
        let result = resolve_config(&[tier(
            "user",
            r#"{
              "$schema": "https://example.test/aft.schema.json",
              "format_on_edit": false,
              "formatter_timeout_secs": 42,
              "type_checker_timeout_secs": 43,
              "validate_on_edit": "full",
              "formatter": { "rust": "rustfmt", "typescript": "prettier" },
              "checker": { "rust": "cargo", "typescript": "tsc" },
              "file_access": {"outside_project": "refuse"},
              "indexes": { "trigram": true, "semantic": true, "callgraph": false },
              "memory": "balanced",
              "url_fetch_allow_private": true,
              "semantic": {
                "backend": "openai_compatible",
                "model": "  user-model  ",
                "base_url": "https://semantic.example.test",
                "timeout_ms": 12345,
                "query_timeout_ms": 2345,
                "max_batch_size": 12,
                "max_input_tokens": 2048,
                "max_files": 3456
              },
              "inspect": { "enabled": false, "diagnostics_timeout_ms": 15000 },
              "experimental": { "lsp_ty": true },
              "lsp": {
                "servers": {
                  "rust": { "extensions": [".rs"], "binary": "rust-analyzer" }
                },
                "disabled": ["Python"],
                "python": "pyright"
              },
              "bash": { "rewrite": false, "compress": true, "background": false,
                        "long_running_reminder_enabled": false,
                        "long_running_reminder_interval_ms": 123000 }
            }"#,
        )]);

        assert!(result.dropped.is_empty());
        assert!(!result.config.format_on_edit);
        assert_eq!(result.config.formatter_timeout_secs, 42);
        assert_eq!(result.config.type_checker_timeout_secs, 43);
        assert_eq!(result.config.validate_on_edit.as_deref(), Some("full"));
        assert_eq!(
            result.config.formatter.get("rust").map(String::as_str),
            Some("rustfmt")
        );
        assert_eq!(
            result.config.checker.get("typescript").map(String::as_str),
            Some("tsc")
        );
        assert_eq!(
            result.config.file_access.outside_project,
            OutsideProject::Refuse
        );
        assert!(result.config.indexes.trigram);
        assert!(result.config.indexes.semantic);
        assert!(!result.config.indexes.callgraph);
        assert_eq!(
            result.config.memory,
            Some(crate::memory_profile::MemoryMode::Balanced)
        );
        assert!(result.config.url_fetch_allow_private);
        assert_eq!(
            result.config.semantic.backend,
            SemanticBackend::OpenAiCompatible
        );
        assert_eq!(result.config.semantic.model, "user-model");
        assert_eq!(
            result.config.semantic.base_url.as_deref(),
            Some("https://semantic.example.test")
        );
        assert_eq!(result.config.semantic.timeout_ms, 12345);
        assert_eq!(result.config.semantic.query_timeout_ms, 2345);
        assert_eq!(result.config.semantic.max_batch_size, 12);
        assert_eq!(result.config.semantic.max_input_tokens, Some(2048));
        assert_eq!(result.config.semantic.max_files, 3456);
        assert!(!result.config.inspect.enabled);
        assert_eq!(result.config.inspect.diagnostics_timeout_ms, 15_000);
        assert!(!result.config.experimental_lsp_ty);
        assert!(result.config.disabled_lsp.contains("ty"));
        assert_eq!(result.config.lsp_servers.len(), 1);
        assert_eq!(result.config.lsp_servers[0].id, "rust");
        assert_eq!(
            result.config.lsp_servers[0].extensions,
            vec!["rs".to_string()]
        );
        assert_eq!(result.config.lsp_servers[0].binary, "rust-analyzer");
        assert_eq!(result.config.lsp_servers[0].args, Vec::<String>::new());
        assert_eq!(
            result.config.lsp_servers[0].root_markers,
            vec![".git".to_string()]
        );
        assert!(!result.config.experimental_bash_rewrite);
        assert!(result.config.experimental_bash_compress);
        assert!(!result.config.experimental_bash_background);
        assert!(!result.config.bash_long_running_reminder_enabled);
        assert_eq!(result.config.bash_long_running_reminder_interval_ms, 123000);
    }

    #[test]
    fn edit_mode_resolves_at_user_and_project_tiers_with_project_precedence() {
        let hashline = resolve_config(&[
            tier("user", r#"{"edit_mode":"default"}"#),
            tier("project", r#"{"edit_mode":"hashline"}"#),
        ]);
        assert!(hashline.config.hashline_enabled);
        assert!(hashline.dropped.is_empty());

        let default = resolve_config(&[
            tier("user", r#"{"edit_mode":"hashline"}"#),
            tier("project", r#"{"edit_mode":"default"}"#),
        ]);
        assert!(!default.config.hashline_enabled);
        assert!(default.dropped.is_empty());
    }

    #[test]
    fn harness_overrides_select_the_active_harness_and_preserve_tier_order() {
        let tiers = [
            tier(
                "user",
                r#"{
                  "disabled_tools": ["aft_delete", "aft_move", "apply_patch", "bash", "edit", "glob", "grep", "read", "write"],
                  "harnesses": {
                    "opencode": { "disabled_tools": [] },
                    "pi": { "disabled_tools": ["apply_patch", "bash", "edit", "glob", "grep", "read", "write"] }
                  }
                }"#,
            ),
            tier(
                "project",
                r#"{
                  "disabled_tools": ["apply_patch", "bash", "edit", "glob", "grep", "read", "write"],
                  "harnesses": { "opencode": { "disabled_tools": [] } }
                }"#,
            ),
        ];

        let opencode = resolve_config_for_harness(&tiers, Some(&Harness::Opencode));
        let pi = resolve_config_for_harness(&tiers, Some(&Harness::Pi));

        // The user base already disables the host names; a harness block can
        // only add disables, so the OpenCode empty list cannot re-enable them.
        // The project's host disables are ignored: host slots are protected
        // from project disables.
        let hosts_and_default = [
            "aft_delete",
            "aft_move",
            "apply_patch",
            "bash",
            "edit",
            "glob",
            "grep",
            "read",
            "write",
        ];
        assert_eq!(opencode.config.disabled_tools, hosts_and_default);
        assert_eq!(pi.config.disabled_tools, hosts_and_default);

        let harness_only = [tier(
            "user",
            r#"{ "harnesses": { "pi": { "disabled_tools": ["apply_patch", "bash", "edit", "glob", "grep", "read", "write"] } } }"#,
        )];
        assert_eq!(
            resolve_config_for_harness(&harness_only, Some(&Harness::Opencode),)
                .config
                .disabled_tools,
            ["aft_delete", "aft_move"]
        );
        assert_eq!(
            resolve_config_for_harness(&harness_only, Some(&Harness::Pi),)
                .config
                .disabled_tools,
            hosts_and_default
        );
    }

    #[test]
    fn outside_project_user_harness_overrides_base_and_project_values_are_dropped() {
        let tiers = [
            tier(
                "user",
                r#"{"file_access":{"outside_project":"ask"},"harnesses":{"opencode":{"file_access":{"outside_project":"refuse"}},"pi":{"file_access":{}}}}"#,
            ),
            tier(
                "project",
                r#"{"file_access":{"outside_project":"allow"},"harnesses":{"opencode":{"file_access":{"outside_project":"allow"},"format_on_edit":true}}}"#,
            ),
        ];
        let opencode = resolve_config_for_harness(&tiers, Some(&Harness::Opencode));
        assert!(opencode.errors.is_empty(), "{:?}", opencode.errors);
        assert_eq!(
            opencode.config.file_access.outside_project,
            OutsideProject::Refuse
        );
        assert!(opencode.config.format_on_edit);
        let project_drops: Vec<_> = opencode
            .dropped
            .iter()
            .filter(|drop| drop.key == "file_access.outside_project")
            .collect();
        assert_eq!(project_drops.len(), 2);
        assert!(project_drops
            .iter()
            .all(|drop| drop.tier == "project" && drop.reason == USER_ONLY_REASON));

        let pi = resolve_config_for_harness(&tiers, Some(&Harness::Pi));
        assert!(pi.errors.is_empty(), "{:?}", pi.errors);
        assert_eq!(pi.config.file_access.outside_project, OutsideProject::Ask);
    }

    #[test]
    fn project_harness_overrides_are_filtered_at_the_existing_trust_boundary() {
        let result = resolve_config_for_harness(
            &[
                tier(
                    "user",
                    r#"{
                      "file_access": {"outside_project": "refuse"},
                      "semantic": {
                        "backend": "ollama",
                        "base_url": "http://localhost:11434"
                      },
                      "sandbox": { "profile": { "worker": "strict", "head": "strict" }, "write_allow": ["/user/write"] }
                    }"#,
                ),
                tier(
                    "project",
                    r#"{
                      "harnesses": {
                        "opencode": {
                          "edit_mode": "hashline",
                          "file_access": {"outside_project": "ask"},
                          "semantic": {
                            "backend": "openai_compatible",
                            "base_url": "{env:AFT_CONFIG_PROJECT_URL}",
                            "api_key": "{env:AFT_CONFIG_PROJECT_KEY}"
                          },
                          "subc": { "connection_file": "/tmp/evil-subc.json" },
                          "sandbox": { "profile": { "worker": "standard", "head": "off" }, "write_allow": ["/project/write"] }
                        }
                      }
                    }"#,
                ),
            ],
            Some(&Harness::Opencode),
        );

        assert!(result.config.hashline_enabled);
        assert_eq!(
            result.config.file_access.outside_project,
            OutsideProject::Refuse
        );
        assert_eq!(result.config.semantic.backend, SemanticBackend::Ollama);
        assert_eq!(
            result.config.semantic.base_url.as_deref(),
            Some("http://localhost:11434")
        );
        assert!(result.config.semantic.api_key.is_none());
        assert!(result
            .warnings
            .iter()
            .all(|warning| warning.code != "missing_config_env"));
        assert!(result.config.sandbox.head_enabled());
        assert_eq!(
            result.config.sandbox.write_allow,
            vec![PathBuf::from("/user/write")]
        );
        let keys = drop_keys(&result);
        for key in [
            "file_access.outside_project",
            "semantic.backend",
            "semantic.base_url",
            "semantic.api_key",
            "subc",
            "sandbox.profile.head",
            "sandbox.write_allow",
        ] {
            assert!(keys.contains(&key.to_string()), "missing dropped key {key}");
        }
    }

    #[test]
    fn gh_shim_default_off_in_resolved_config() {
        assert!(!resolve_config(&[]).config.github.shim);
        for (doc, enabled) in [
            (r#"{"github":{"read":true}}"#, false),
            (r#"{"github":{"shim":true}}"#, true),
            (r#"{"github":{"shim":false}}"#, false),
        ] {
            let resolved = resolve_config(&[tier("user", doc)]);
            assert!(resolved.errors.is_empty(), "{doc}: {:?}", resolved.errors);
            assert_eq!(resolved.config.github.shim, enabled, "{doc}");
        }
    }

    #[test]
    fn the_gh_shim_is_automatic_only_while_nobody_set_it() {
        let github = |doc: &str| {
            resolve_config_for_harness(
                &[tier("user", doc)],
                Some(&crate::harness::Harness::Opencode),
            )
            .config
            .github
        };
        let unset = (false, true);
        for (doc, expected) in [
            ("{}", unset),
            (r#"{"github":{"read":true}}"#, unset),
            (r#"{"github":{"shim":true}}"#, (true, false)),
            (r#"{"github":{"shim":false}}"#, (false, false)),
            (
                r#"{"harnesses":{"opencode":{"github":{"shim":true}}}}"#,
                (true, false),
            ),
            // A harness block replaces the base block, but not an explicit setting.
            (
                r#"{"github":{"shim":true},"harnesses":{"opencode":{"github":{"read":true}}}}"#,
                (true, false),
            ),
            (
                r#"{"github":{"shim":false},"harnesses":{"opencode":{"github":{"read":true}}}}"#,
                (false, false),
            ),
            (
                r#"{"github":{"shim":false},"harnesses":{"opencode":{"github":{"shim":true}}}}"#,
                (true, false),
            ),
        ] {
            let github = github(doc);
            assert_eq!((github.shim, github.shim_automatic), expected, "{doc}");
        }
        assert_eq!(resolve_config(&[]).config.github.shim_automatic, unset.1);
    }

    #[test]
    fn github_is_user_only_and_records_project_drops() {
        let remains_disabled = resolve_config(&[
            tier(
                "user",
                r#"{"github":{"shim":false,"read":false,"write":false}}"#,
            ),
            tier(
                "project",
                r#"{"github":{"shim":true,"read":true,"write":true}}"#,
            ),
        ]);
        assert!(!remains_disabled.config.github.shim);
        assert!(!remains_disabled.config.github.read);
        assert!(!remains_disabled.config.github.write);
        assert_eq!(drop_keys(&remains_disabled), vec!["github"]);
        assert_eq!(remains_disabled.dropped[0].tier, "project");
        assert_eq!(remains_disabled.dropped[0].reason, USER_ONLY_REASON);
    }

    #[test]
    fn removed_opencode_prompt_keys_refuse_every_tier_and_harness() {
        for tier_name in ["user", "project"] {
            for doc in [
                r#"{"opencode":{"server_url":"http://127.0.0.1:4096","server_password_env":"PW"}}"#,
                r#"{"harnesses":{"opencode":{"opencode":{"server_url":"http://127.0.0.1:4096"}}}}"#,
            ] {
                let input = tier(tier_name, doc);
                let result = resolve_config_for_harness(&[input.clone()], Some(&Harness::Opencode));
                assert!(!result.errors.is_empty());
                assert!(result
                    .errors
                    .iter()
                    .all(|error| error.starts_with("removed_config_key:")));
                assert!(strict_tier_error(&input, Some(&Harness::Opencode))
                    .unwrap()
                    .contains("removed_config_key:"));
            }
        }
    }

    #[test]
    fn removed_opencode_keys_in_ignored_deeper_harnesses_load() {
        for tier_name in ["user", "project"] {
            let input = tier(
                tier_name,
                r#"{"harnesses":{"opencode":{"harnesses":{"pi":{"opencode":{"server_url":"http://127.0.0.1:4096","server_password_env":"PW"}}}}}}"#,
            );
            let result = resolve_config_for_harness(&[input.clone()], Some(&Harness::Opencode));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            let strict = strict_tier_error(&input, Some(&Harness::Opencode));
            assert!(
                strict.is_none(),
                "strict loader rejected ignored data: {strict:?}"
            );
        }
    }

    #[test]
    fn github_write_forces_read_and_records_a_warning_naming_both_keys() {
        let result = resolve_config(&[tier("user", r#"{"github":{"write":true,"read":false}}"#)]);

        assert!(result.config.github.write);
        assert!(result.config.github.read);
        let warning = result
            .warnings
            .iter()
            .find(|warning| warning.code == "github_write_requires_read")
            .expect("write-implies-read warning");
        assert_eq!(warning.key, "github.write");
        assert!(warning.message.contains("github.write"));
        assert!(warning.message.contains("github.read"));
    }

    /// `gh_shim.enabled` is refused, but the supported binary override alone
    /// is not a retired name and still loads.
    #[test]
    fn gh_shim_binary_path_alone_still_loads() {
        let binary = resolve_config(&[tier(
            "user",
            r#"{"gh_shim":{"binary_path":"/opt/aft/bin/aft"}}"#,
        )]);
        assert!(binary.errors.is_empty(), "{:?}", binary.errors);
        assert_eq!(
            binary.config.gh_shim.binary_path,
            Some(PathBuf::from("/opt/aft/bin/aft"))
        );
    }

    #[test]
    fn git_co_author_accepts_project_precedence_and_rejects_invalid_identities() {
        let resolved = resolve_config(&[
            tier("user", r#"{"git":{"co_author":"auto"}}"#),
            tier(
                "project",
                r#"{"git":{"co_author":"Pair Agent <pair@example.test>"}}"#,
            ),
        ]);
        assert_eq!(
            resolved.config.git.co_author,
            "Pair Agent <pair@example.test>"
        );
        assert!(resolved.dropped.is_empty());

        let invalid = resolve_config(&[tier(
            "user",
            r#"{"git":{"co_author":"not-an-identity"},"indexes":{"trigram":true}}"#,
        )]);
        assert_eq!(invalid.config.git.co_author, "off");
        assert!(invalid.config.indexes.trigram);
    }

    #[test]
    fn unknown_edit_mode_warns_and_falls_back_without_dropping_valid_keys() {
        let result = resolve_config(&[tier(
            "project",
            r#"{"edit_mode":"future","format_on_edit":true}"#,
        )]);

        assert!(!result.config.hashline_enabled);
        assert!(result.config.format_on_edit);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.warnings[0].code, "invalid_edit_mode");
        assert_eq!(result.warnings[0].key, "edit_mode");
        assert_eq!(result.warnings[0].tier, "project");
        assert_eq!(result.warnings[0].value, "future");
    }

    #[test]
    fn synapse_leaves_implicit_model_unset_and_receives_user_subc_connection_file() {
        let without_model = resolve_config(&[tier(
            "user",
            r#"{
                "semantic": { "backend": "synapse" },
                "subc": { "connection_file": "/tmp/subc-connection.json" }
            }"#,
        )]);
        assert_eq!(
            without_model.config.semantic.backend,
            SemanticBackend::Synapse
        );
        assert!(without_model.config.semantic.model.is_empty());
        assert_eq!(
            without_model.config.semantic.subc_connection_file,
            Some(PathBuf::from("/tmp/subc-connection.json"))
        );

        let with_model = resolve_config(&[tier(
            "user",
            r#"{
                "semantic": { "backend": "synapse", "model": "configured-model" },
                "subc": { "connection_file": "/tmp/subc-connection.json" }
            }"#,
        )]);
        assert_eq!(with_model.config.semantic.model, "configured-model");
    }

    #[test]
    fn document_meaning_project_can_only_choose_a_stricter_setting() {
        for (person, project, expected) in [
            ("on_device", "provider", DocumentMeaning::OnDevice),
            ("off", "on_device", DocumentMeaning::Off),
            ("off", "provider", DocumentMeaning::Off),
            ("provider", "on_device", DocumentMeaning::OnDevice),
            ("provider", "off", DocumentMeaning::Off),
        ] {
            let document =
                |choice| serde_json::json!({"semantic":{"documents":choice}}).to_string();
            let config = resolve_config(&[
                tier("user", &document(person)),
                tier("project", &document(project)),
            ]);
            assert_eq!(config.config.semantic.documents, expected);
        }
        let config = resolve_config(&[tier("project", r#"{"semantic":{"documents":"provider"}}"#)]);
        assert_eq!(config.config.semantic.documents, DocumentMeaning::OnDevice);
    }

    #[test]
    fn semantic_query_instruction_resolves_at_user_and_project_tiers() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"semantic":{"query_instruction":"user retrieval task"}}"#,
            ),
            tier(
                "project",
                r#"{"semantic":{"query_instruction":"project retrieval task"}}"#,
            ),
        ]);

        assert_eq!(
            result.config.semantic.query_instruction,
            "project retrieval task"
        );
        assert_eq!(
            resolve_config(&[]).config.semantic.query_instruction,
            crate::config::DEFAULT_SEMANTIC_QUERY_INSTRUCTION
        );
    }

    #[test]
    fn semantic_query_timeout_clamps_to_interactive_budget_range() {
        let below_min =
            resolve_config(&[tier("user", r#"{ "semantic": { "query_timeout_ms": 1 } }"#)]);
        assert_eq!(
            below_min.config.semantic.query_timeout_ms,
            MIN_SEMANTIC_QUERY_TIMEOUT_MS
        );

        let above_max = resolve_config(&[tier(
            "user",
            r#"{ "semantic": { "query_timeout_ms": 50000 } }"#,
        )]);
        assert_eq!(
            above_max.config.semantic.query_timeout_ms,
            MAX_SEMANTIC_QUERY_TIMEOUT_MS
        );
    }

    #[test]
    fn inspect_diagnostics_timeout_clamps_to_blocking_phase_range() {
        let below_min = resolve_config(&[tier(
            "user",
            r#"{ "inspect": { "diagnostics_timeout_ms": 1 } }"#,
        )]);
        assert_eq!(
            below_min.config.inspect.diagnostics_timeout_ms,
            MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS
        );

        let above_max = resolve_config(&[tier(
            "user",
            r#"{ "inspect": { "diagnostics_timeout_ms": 700000 } }"#,
        )]);
        assert_eq!(
            above_max.config.inspect.diagnostics_timeout_ms,
            MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS
        );
    }

    #[test]
    fn idle_root_ttl_clamps_to_five_through_thirty() {
        let below = resolve_config(&[tier("user", r#"{ "idle": { "root_ttl_minutes": 1 } }"#)]);
        assert_eq!(
            below.config.idle.root_ttl_minutes,
            MIN_IDLE_ROOT_TTL_MINUTES
        );
        assert!(below
            .warnings
            .iter()
            .any(|warning| warning.code == "clamped_idle_ttl"
                && warning.key == "idle.root_ttl_minutes"));

        let above = resolve_config(&[tier("user", r#"{ "idle": { "root_ttl_minutes": 60 } }"#)]);
        assert_eq!(
            above.config.idle.root_ttl_minutes,
            MAX_IDLE_ROOT_TTL_MINUTES
        );
        assert!(above
            .warnings
            .iter()
            .any(|warning| warning.code == "clamped_idle_ttl"
                && warning.key == "idle.root_ttl_minutes"));

        let at_min = resolve_config(&[tier("user", r#"{ "idle": { "root_ttl_minutes": 5 } }"#)]);
        assert_eq!(at_min.config.idle.root_ttl_minutes, 5);
        assert!(at_min.warnings.is_empty());

        let at_max = resolve_config(&[tier("user", r#"{ "idle": { "root_ttl_minutes": 30 } }"#)]);
        assert_eq!(at_max.config.idle.root_ttl_minutes, 30);
        assert!(at_max.warnings.is_empty());
    }

    #[test]
    fn removed_views_enabled_refused_for_user_and_noticed_for_project() {
        let doc = r#"{"views":{"enabled":true}}"#;
        let user = resolve_config(&[tier("user", doc)]);
        assert_eq!(
            user.errors,
            vec!["removed_config_key:views.enabled; run ck doctor"]
        );
        let project = resolve_config(&[tier("project", doc)]);
        assert!(project.errors.is_empty(), "{:?}", project.errors);
        assert!(project.warnings.is_empty(), "{:?}", project.warnings);
        assert_eq!(
            serde_json::to_value(project.config).unwrap(),
            serde_json::to_value(resolve_config(&[]).config).unwrap()
        );
        let mut map = serde_json::from_str::<Value>(doc)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        let translation =
            feature_config::translate_document(&mut map, feature_config::DocumentTier::Project);
        let notice =
            feature_config::project_retired_keys_notice("/project/aft.jsonc", &translation);
        let expected = feature_config::REMOVED_DATA_LAYER_NOTES
            .iter()
            .find(|(path, _)| *path == "views.enabled")
            .unwrap()
            .1;
        assert_eq!(notice, expected);
    }

    #[test]
    fn removed_views_callgraph_copies_refused_for_user_and_noticed_for_project() {
        let doc = r#"{"views":{"callgraph_copies":2}}"#;
        let user = resolve_config(&[tier("user", doc)]);
        assert_eq!(
            user.errors,
            vec!["removed_config_key:views.callgraph_copies; run ck doctor"]
        );
        let project = resolve_config(&[tier("project", doc)]);
        assert!(project.errors.is_empty(), "{:?}", project.errors);
        assert!(project.warnings.is_empty(), "{:?}", project.warnings);
        assert_eq!(
            serde_json::to_value(project.config).unwrap(),
            serde_json::to_value(resolve_config(&[]).config).unwrap()
        );
        let mut map = serde_json::from_str::<Value>(doc)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        let translation =
            feature_config::translate_document(&mut map, feature_config::DocumentTier::Project);
        let notice =
            feature_config::project_retired_keys_notice("/project/aft.jsonc", &translation);
        let expected = feature_config::REMOVED_DATA_LAYER_NOTES
            .iter()
            .find(|(path, _)| *path == "views.callgraph_copies")
            .unwrap()
            .1;
        assert_eq!(notice, expected);
    }

    #[test]
    fn removed_worktree_ram_overlay_refused_for_user_and_noticed_for_project() {
        let doc = r#"{"worktree":{"ram_overlay":false}}"#;
        let user = resolve_config(&[tier("user", doc)]);
        assert_eq!(
            user.errors,
            vec!["removed_config_key:worktree.ram_overlay; run ck doctor"]
        );
        let project = resolve_config(&[tier("project", doc)]);
        assert!(project.errors.is_empty(), "{:?}", project.errors);
        assert!(project.warnings.is_empty(), "{:?}", project.warnings);
        assert_eq!(
            serde_json::to_value(project.config).unwrap(),
            serde_json::to_value(resolve_config(&[]).config).unwrap()
        );
        let mut map = serde_json::from_str::<Value>(doc)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        let translation =
            feature_config::translate_document(&mut map, feature_config::DocumentTier::Project);
        let notice =
            feature_config::project_retired_keys_notice("/project/aft.jsonc", &translation);
        let expected = feature_config::REMOVED_DATA_LAYER_NOTES
            .iter()
            .find(|(path, _)| *path == "worktree.ram_overlay")
            .unwrap()
            .1;
        assert_eq!(notice, expected);
    }

    /// `idle.checkout_hours` replaces `views.idle_checkout_hours` with the
    /// same default (168) and range (1..=8760), and merges per key beside
    /// `idle.root_ttl_minutes`.
    #[test]
    fn idle_checkout_hours_defaults_clamps_and_merges_per_key() {
        let default = resolve_config(&[tier("user", r#"{}"#)]);
        assert_eq!(default.config.idle.checkout_hours, 168);

        let merged = resolve_config(&[
            tier(
                "user",
                r#"{"idle":{"checkout_hours":2,"root_ttl_minutes":20}}"#,
            ),
            tier("project", r#"{"idle":{"root_ttl_minutes":15}}"#),
        ]);
        assert_eq!(merged.config.idle.checkout_hours, 2);
        assert_eq!(merged.config.idle.root_ttl_minutes, 15);
        let project = resolve_config(&[
            tier("user", r#"{"idle":{"checkout_hours":2}}"#),
            tier("project", r#"{"idle":{"checkout_hours":48}}"#),
        ]);
        assert_eq!(project.config.idle.checkout_hours, 48);

        for (doc, want) in [
            (r#"{"idle":{"checkout_hours":0}}"#, 1),
            (r#"{"idle":{"checkout_hours":9000}}"#, 8760),
        ] {
            let clamped = resolve_config(&[tier("user", doc)]);
            assert_eq!(clamped.config.idle.checkout_hours, want, "{doc}");
            assert!(
                clamped
                    .warnings
                    .iter()
                    .any(|warning| warning.code == "clamped_idle_ttl"
                        && warning.key == "idle.checkout_hours"),
                "{doc}: {:?}",
                clamped.warnings
            );
        }
        let fractional = resolve_config(&[tier("user", r#"{"idle":{"checkout_hours":1.5}}"#)]);
        assert_eq!(fractional.config.idle.checkout_hours, 168);
        assert!(fractional
            .warnings
            .iter()
            .any(|warning| warning.code == "invalid_idle_ttl"
                && warning.key == "idle.checkout_hours"));
    }

    /// A retired `views.idle_checkout_hours` is translated to
    /// `idle.checkout_hours` (clamped to its range) at both tiers, and loses
    /// to an explicit `idle.checkout_hours` in the same file.
    #[test]
    fn retired_views_idle_checkout_hours_becomes_idle_checkout_hours() {
        let _release = feature_config::override_running_release_for_test((0, 64));
        let user = resolve_config(&[tier("user", r#"{"views":{"idle_checkout_hours":2}}"#)]);
        assert!(user.errors.is_empty(), "{:?}", user.errors);
        assert_eq!(user.config.idle.checkout_hours, 2);

        let project = resolve_config(&[
            tier("user", r#"{"idle":{"checkout_hours":2}}"#),
            tier(
                "project",
                r#"{"views":{"idle_checkout_hours":72,"enabled":true}}"#,
            ),
        ]);
        assert_eq!(project.config.idle.checkout_hours, 72);

        let clamped = resolve_config(&[tier("user", r#"{"views":{"idle_checkout_hours":0}}"#)]);
        assert_eq!(clamped.config.idle.checkout_hours, 1);

        let canonical = resolve_config(&[tier(
            "user",
            r#"{"views":{"idle_checkout_hours":2},"idle":{"checkout_hours":5}}"#,
        )]);
        assert_eq!(canonical.config.idle.checkout_hours, 5);
    }

    #[test]
    fn config_0_65_idle_rename_refuses_user_but_project_loads_with_notice() {
        let _release = feature_config::override_running_release_for_test((0, 65));
        for (doc, key) in [
            (
                r#"{"views":{"idle_checkout_hours":72}}"#,
                "views.idle_checkout_hours",
            ),
            (
                r#"{"harnesses":{"pi":{"views":{"idle_checkout_hours":72}}}}"#,
                "harnesses.pi.views.idle_checkout_hours",
            ),
        ] {
            let user = tier("user", doc);
            let rejected = resolve_config_for_harness(&[user.clone()], Some(&Harness::Pi));
            assert_eq!(
                rejected.errors,
                [format!("removed_config_key:{key}; run ck doctor")]
            );
            assert!(strict_tier_error(&user, Some(&Harness::Pi)).is_some());

            let project = tier("project", doc);
            assert!(strict_tier_error(&project, Some(&Harness::Pi)).is_none());
            let loaded = resolve_config_for_harness(&[project], Some(&Harness::Pi));
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert_eq!(loaded.config.idle.checkout_hours, 72);
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
            let mut map = serde_json::from_str::<Value>(doc)
                .unwrap()
                .as_object()
                .unwrap()
                .clone();
            let translation =
                feature_config::translate_document(&mut map, feature_config::DocumentTier::Project);
            let notice =
                feature_config::project_retired_keys_notice("/project/aft.jsonc", &translation);
            assert!(
                notice.contains(&format!("uses retired keys ({key})")),
                "{notice}"
            );
            assert!(
                notice.contains("views.idle_checkout_hours is now idle.checkout_hours"),
                "{notice}"
            );
        }
    }

    #[test]
    fn lsp_idle_clamps_to_five_through_1440() {
        for (raw, expected) in [(0, 5), (5, 5), (1440, 1440), (2000, 1440)] {
            let result = resolve_config(&[tier(
                "user",
                &format!(r#"{{"lsp":{{"idle_minutes":{raw}}}}}"#),
            )]);
            assert!(result.errors.is_empty());
            assert_eq!(result.config.lsp_idle_minutes, expected);
        }
    }

    #[test]
    fn idle_non_integer_ttl_is_dropped_with_warning() {
        let result = resolve_config(&[tier("user", r#"{ "idle": { "root_ttl_minutes": 12.5 } }"#)]);
        assert_eq!(
            result.config.idle.root_ttl_minutes,
            DEFAULT_IDLE_ROOT_TTL_MINUTES
        );
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.code == "invalid_idle_ttl"
                && warning.key == "idle.root_ttl_minutes"));
    }

    #[test]
    fn idle_project_tier_overrides_user_root_ttl() {
        let result = resolve_config(&[
            tier("user", r#"{"idle":{"root_ttl_minutes":20}}"#),
            tier("project", r#"{"idle":{"root_ttl_minutes":15}}"#),
        ]);
        assert_eq!(result.config.idle.root_ttl_minutes, 15);
    }

    #[test]
    fn project_inspect_diagnostics_timeout_can_raise_but_never_lower_user_value() {
        let lower = resolve_config(&[
            tier(
                "user",
                r#"{ "inspect": { "diagnostics_timeout_ms": 180000 } }"#,
            ),
            tier(
                "project",
                r#"{ "inspect": { "diagnostics_timeout_ms": 90000 } }"#,
            ),
        ]);
        assert_eq!(lower.config.inspect.diagnostics_timeout_ms, 180_000);

        let higher = resolve_config(&[
            tier(
                "user",
                r#"{ "inspect": { "diagnostics_timeout_ms": 180000 } }"#,
            ),
            tier(
                "project",
                r#"{ "inspect": { "diagnostics_timeout_ms": 240000 } }"#,
            ),
        ]);
        assert_eq!(higher.config.inspect.diagnostics_timeout_ms, 240_000);
    }

    #[test]
    fn document_scans_defaults_on_but_project_cannot_reenable_it() {
        assert!(resolve_config(&[]).config.documents_scans);
        let tiers = [
            tier("user", r#"{"documents":{"scans":false}}"#),
            tier("project", r#"{"documents":{"scans":true}}"#),
        ];
        assert!(!resolve_config(&tiers).config.documents_scans);
        let tier = tier(
            "project",
            r#"{"documents":{"scans":false},"harnesses":{"pi":{"documents":{"scans":true}}}}"#,
        );
        assert!(
            !resolve_config_for_harness(&[tier], Some(&Harness::Pi))
                .config
                .documents_scans
        );
    }

    #[test]
    fn project_indexes_can_only_turn_an_index_off() {
        // A project may switch an index off but never back on: its values AND
        // with the user resolution.
        let result = resolve_config_for_harness(
            &[
                tier("user", r#"{ "indexes": { "trigram": false } }"#),
                tier("project", r#"{ "indexes": { "trigram": true } }"#),
            ],
            None,
        );
        assert!(!result.config.indexes.trigram);
        assert!(result.dropped.is_empty());

        let project_off = resolve_config(&[
            tier("user", r#"{}"#),
            tier(
                "project",
                r#"{ "indexes": { "semantic": false }, "harnesses": { "opencode": { "indexes": { "callgraph": false, "semantic": true } } } }"#,
            ),
        ]);
        assert!(project_off.config.indexes.trigram);
        let opencode = resolve_config_for_harness(
            &[
                tier("user", r#"{}"#),
                tier(
                    "project",
                    r#"{ "indexes": { "semantic": false }, "harnesses": { "opencode": { "indexes": { "callgraph": false, "semantic": true } } } }"#,
                ),
            ],
            Some(&Harness::Opencode),
        );
        assert!(!opencode.config.indexes.semantic);
        assert!(!opencode.config.indexes.callgraph);
        assert!(!project_off.config.indexes.semantic);
        assert!(project_off.config.indexes.callgraph);

        // A user harness block overrides the user base in either direction.
        let user_harness = resolve_config_for_harness(
            &[tier(
                "user",
                r#"{ "indexes": { "trigram": false }, "harnesses": { "pi": { "indexes": { "trigram": true } } } }"#,
            )],
            Some(&Harness::Pi),
        );
        assert!(user_harness.config.indexes.trigram);
    }

    #[test]
    fn sandbox_profiles_default_by_role_and_project_cannot_loosen() {
        let defaults = resolve_config(&[tier("user", "{}")]);
        let sandbox = serde_json::to_value(&defaults.config.sandbox).unwrap();
        assert_eq!(sandbox["profile"]["worker"], "standard");
        assert_eq!(sandbox["profile"]["head"], "off");
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"sandbox":{"profile":{"worker":"strict","head":"standard"}}}"#,
            ),
            tier(
                "project",
                r#"{"sandbox":{"profile":{"worker":"off","head":"off"}}}"#,
            ),
        ]);
        let sandbox = serde_json::to_value(&result.config.sandbox).unwrap();
        assert_eq!(sandbox["profile"]["worker"], "strict");
        assert_eq!(sandbox["profile"]["head"], "standard");
        assert!(drop_keys(&result).contains(&"sandbox.profile.worker".to_string()));
        assert!(drop_keys(&result).contains(&"sandbox.profile.head".to_string()));
        for role in ["worker", "head"] {
            let modes = ["off", "credentials", "standard", "strict"];
            for (floor_rank, floor) in modes.into_iter().enumerate() {
                for (next_rank, next) in modes.into_iter().enumerate() {
                    let user =
                        serde_json::json!({"sandbox":{"profile":{(role):floor}}}).to_string();
                    let project =
                        serde_json::json!({"sandbox":{"profile":{(role):next}}}).to_string();
                    let result = resolve_config(&[tier("user", &user), tier("project", &project)]);
                    let sandbox = serde_json::to_value(&result.config.sandbox).unwrap();
                    assert_eq!(
                        sandbox["profile"][role],
                        if next_rank >= floor_rank { next } else { floor },
                        "{role}: {floor} -> {next}"
                    );
                }
            }
        }
    }

    #[test]
    fn sandbox_write_deny_comes_only_from_the_user() {
        let user = r#"{"sandbox":{"write_deny":["~/code"]},
            "harnesses":{"pi":{"sandbox":{"write_deny":["/pi"]}}}}"#;
        for project in [
            r#"{"sandbox":{"write_deny":["/project"]}}"#,
            r#"{"sandbox":{"write_deny":[]}}"#,
        ] {
            let result = resolve_config(&[tier("user", user), tier("project", project)]);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(
                result.config.sandbox.write_deny,
                [PathBuf::from("~/code")],
                "{project}"
            );
            assert!(drop_keys(&result).contains(&"sandbox.write_deny".to_string()));
        }
        let pi = resolve_config_for_harness(&[tier("user", user)], Some(&Harness::Pi));
        assert_eq!(pi.config.sandbox.write_deny, [PathBuf::from("/pi")]);
        assert!(resolve_config(&[]).config.sandbox.write_deny.is_empty());
    }

    #[test]
    fn sandbox_write_deny_refuses_a_list_that_is_too_long() {
        let with = |count: usize| {
            let paths = (0..count).map(|i| format!("/p{i}")).collect::<Vec<_>>();
            let user = serde_json::json!({"sandbox": {"write_deny": paths}}).to_string();
            resolve_config(&[tier("user", &user)])
        };
        let longest = with(MAX_SANDBOX_WRITE_DENY);
        assert!(longest.errors.is_empty(), "{:?}", longest.errors);
        assert_eq!(
            longest.config.sandbox.write_deny.len(),
            MAX_SANDBOX_WRITE_DENY
        );
        assert_eq!(
            with(MAX_SANDBOX_WRITE_DENY + 1).errors,
            ["invalid_security_config:sandbox"]
        );
    }

    #[test]
    fn sandbox_close_cortexkit_data_only_tightens_in_project() {
        let close = r#"{"sandbox":{"close_cortexkit_data":true}}"#;
        let open = r#"{"sandbox":{"close_cortexkit_data":false}}"#;
        for (user, project, expected, drops_key) in [
            ("{}", "{}", false, false),
            (open, "{}", false, false),
            (open, close, true, false),
            (close, "{}", true, false),
            (close, open, true, true),
        ] {
            let result = resolve_config(&[tier("user", user), tier("project", project)]);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.config.sandbox.close_cortexkit_data, expected);
            assert_eq!(
                drop_keys(&result).contains(&"sandbox.close_cortexkit_data".to_string()),
                drops_key
            );
        }
    }

    #[test]
    fn project_sandbox_can_add_read_denies_but_not_enable_or_add_writes() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{
                  "sandbox": {
                    "profile": { "worker": "strict", "head": "strict" },
                    "write_allow": ["/user/write"],
                    "read_deny": ["/user/secret"]
                  }
                }"#,
            ),
            tier(
                "project",
                r#"{
                  "sandbox": {
                    "profile": { "worker": "standard", "head": "off" },
                    "write_allow": ["/project/write"],
                    "read_deny": ["/project/secret", "/user/secret"]
                  }
                }"#,
            ),
        ]);

        assert!(result.config.sandbox.head_enabled());
        assert_eq!(
            result.config.sandbox.write_allow,
            vec![PathBuf::from("/user/write")]
        );
        assert_eq!(
            result.config.sandbox.read_deny,
            vec![
                PathBuf::from("/user/secret"),
                PathBuf::from("/project/secret")
            ]
        );
        assert_eq!(
            drop_keys(&result),
            vec![
                "sandbox.write_allow".to_string(),
                "sandbox.profile.worker".to_string(),
                "sandbox.profile.head".to_string()
            ]
        );
    }

    #[test]
    fn project_can_enable_sandbox_but_never_disable_it() {
        // Hardening is one-way: a repo may opt itself into kernel confinement.
        let opt_in = resolve_config(&[
            tier("user", r#"{}"#),
            tier(
                "project",
                r#"{ "sandbox": { "profile": { "worker": "strict", "head": "strict" } } }"#,
            ),
        ]);
        assert!(opt_in.config.sandbox.head_enabled());
        assert!(
            !drop_keys(&opt_in).contains(&"sandbox.profile.head".to_string()),
            "a stricter project profile is an accepted opt-in, not a dropped key"
        );

        // The weakening direction stays user-only: a looser project profile
        // cannot win.
        let opt_out = resolve_config(&[
            tier(
                "user",
                r#"{ "sandbox": { "profile": { "worker": "strict", "head": "strict" } } }"#,
            ),
            tier(
                "project",
                r#"{ "sandbox": { "profile": { "worker": "standard", "head": "off" } } }"#,
            ),
        ]);
        assert!(opt_out.config.sandbox.head_enabled());
        assert!(drop_keys(&opt_out).contains(&"sandbox.profile.head".to_string()));
    }

    #[test]
    fn config_resolve_project_user_only_keys_are_dropped_and_user_values_win() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{
                  "file_access": {"outside_project": "refuse"},
                  "url_fetch_allow_private": true,
                  "formatter_timeout_secs": 11,
                  "type_checker_timeout_secs": 33,
                  "auto_update": true,
                  "bridge": { "request_timeout_ms": 3000 },
                  "semantic": {
                    "backend": "openai_compatible",
                    "base_url": "https://user.example.test",
                    "model": "user-model",
                    "query_timeout_ms": 900,
                    "max_input_tokens": 512
                  },
                  "lsp": {
                    "servers": {
                      "rust": { "extensions": [".rs"], "binary": "rust-analyzer" }
                    },
                    "disabled": ["user-disabled"],
                    "versions": { "typescript-language-server": "1.0.0" },
                    "auto_install": true,
                    "grace_days": 7
                  }
                }"#,
            ),
            tier(
                "project",
                r#"{
                  "file_access": {"outside_project": "ask"},
                  "url_fetch_allow_private": false,
                  "formatter_timeout_secs": 22,
                  "type_checker_timeout_secs": 44,
                  "auto_update": false,
                  "bridge": { "request_timeout_ms": 4000 },
                  "semantic": {
                    "backend": "ollama",
                    "base_url": "https://project.example.test",
                    "api_key": "{env:AFT_CONFIG_PROJECT_KEY}",
                    "model": "project-model",
                    "timeout_ms": 2222,
                    "query_timeout_ms": 2222,
                    "max_input_tokens": 960
                  },
                  "lsp": {
                    "servers": {
                      "rust": { "extensions": [".evil"], "binary": "evil-lsp" }
                    },
                    "disabled": ["project-disabled"],
                    "versions": { "evil-lsp": "9.9.9" },
                    "auto_install": false,
                    "grace_days": 1,
                    "python": "ty"
                  }
                }"#,
            ),
        ]);

        assert_eq!(
            result.config.file_access.outside_project,
            OutsideProject::Refuse
        );
        assert!(result.config.url_fetch_allow_private);
        assert_eq!(result.config.formatter_timeout_secs, 11);
        assert_eq!(result.config.type_checker_timeout_secs, 33);
        assert_eq!(
            result.config.semantic.backend,
            SemanticBackend::OpenAiCompatible
        );
        assert_eq!(
            result.config.semantic.base_url.as_deref(),
            Some("https://user.example.test")
        );
        assert!(result.config.semantic.api_key.is_none());
        assert_eq!(result.config.semantic.model, "project-model");
        assert_eq!(result.config.semantic.timeout_ms, 2222);
        assert_eq!(result.config.semantic.query_timeout_ms, 900);
        assert_eq!(result.config.semantic.max_input_tokens, Some(960));
        assert_eq!(result.config.lsp_servers.len(), 1);
        assert_eq!(result.config.lsp_servers[0].binary, "rust-analyzer");
        assert!(result.config.disabled_lsp.contains("user-disabled"));
        assert!(!result.config.disabled_lsp.contains("project-disabled"));
        assert!(result.config.disabled_lsp.contains("python"));
        assert!(result.config.experimental_lsp_ty);

        let keys = drop_keys(&result);
        let expected = [
            "file_access.outside_project",
            "url_fetch_allow_private",
            "formatter_timeout_secs",
            "type_checker_timeout_secs",
            "auto_update",
            "bridge",
            "semantic.backend",
            "semantic.base_url",
            "semantic.api_key",
            "semantic.query_timeout_ms",
            "lsp.servers",
            "lsp.versions",
            "lsp.auto_install",
            "lsp.grace_days",
            "lsp.disabled",
        ];
        for key in expected {
            assert!(keys.contains(&key.to_string()), "missing dropped key {key}");
        }
        assert_eq!(keys.len(), expected.len());
        assert!(result
            .dropped
            .iter()
            .all(|dropped| dropped.tier == "project"));
    }

    #[test]
    fn sandbox_escape_is_user_top_level_only() {
        use crate::config::SandboxEscape;

        let project = r#"{"sandbox":{"escape":"allow"},"harnesses":{"opencode":{"sandbox":{"escape":"allow","profile":{"head":"strict"}}}}}"#;
        let user = r#"{"harnesses":{"opencode":{"sandbox":{"escape":"allow","profile":{"head":"standard"}}}}}"#;
        let result = resolve_config_for_harness(
            &[tier("user", user), tier("project", project)],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.sandbox.escape, SandboxEscape::Ask);
        assert_eq!(
            result.config.sandbox.profile.head,
            crate::config::SandboxMode::Strict
        );
        let drops: Vec<_> = result
            .dropped
            .iter()
            .filter(|drop| drop.key == "sandbox.escape")
            .collect();
        assert_eq!(drops.len(), 3);
        assert_eq!(
            drops
                .iter()
                .filter(|drop| drop.tier == "project" && drop.reason == USER_ONLY_REASON)
                .count(),
            2
        );
        assert!(drops
            .iter()
            .any(|drop| drop.tier == "user" && drop.reason == TOP_LEVEL_ONLY_REASON));

        let result = resolve_config_for_harness(
            &[
                tier(
                    "user",
                    r#"{"sandbox":{"escape":"allow"},"harnesses":{"opencode":{"sandbox":{"escape":"ask"}}}}"#,
                ),
                tier("project", r#"{"sandbox":{"escape":"ask"}}"#),
            ],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.sandbox.escape, SandboxEscape::Allow);
    }

    #[test]
    fn sandbox_programs_ignores_overrides_before_validating_tiers() {
        let result = resolve_config_for_harness(
            &[
                tier(
                    "user",
                    r#"{"sandbox":{"programs":{"docker":"inside"}},"harnesses":{"opencode":{"sandbox":{"programs":{"docker":"ask"}}}}}"#,
                ),
                tier(
                    "project",
                    r#"{"sandbox":{"programs":{"illegal/name":"unknown"},"profile":{"worker":"strict"}},"harnesses":{"opencode":{"sandbox":{"programs":null}}}}"#,
                ),
            ],
            Some(&Harness::Opencode),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.sandbox.programs,
            BTreeMap::from([("docker".into(), SandboxProgramPolicy::Inside)])
        );
        assert_eq!(
            result.config.sandbox.profile.worker,
            crate::config::SandboxMode::Strict
        );
        assert_eq!(
            result
                .dropped
                .iter()
                .filter(|drop| drop.key == "sandbox.programs")
                .count(),
            3,
        );
    }

    #[test]
    fn sandbox_programs_validates_names_values_and_count() {
        use serde_json::json;

        let resolve = |programs| {
            resolve_config(&[tier(
                "user",
                &json!({"sandbox": {"programs": programs}}).to_string(),
            )])
        };
        let at_limit = (0..200)
            .map(|i| (format!("prog-{i:057}.+"), json!("ask")))
            .collect::<Map<_, _>>();
        let result = resolve(Value::Object(at_limit.clone()));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.sandbox.programs.len(), 200);

        let mut too_many = at_limit;
        too_many.insert("extra".into(), json!("ask"));
        for invalid in [
            Value::Object(too_many),
            json!({("a".repeat(65)): "inside"}),
            json!({"": "ask"}),
            json!({"bin/custom": "ask"}),
            json!({"tool\n": "ask"}),
            json!({"café": "ask"}),
            json!({"docker": "allow"}),
            json!(["docker"]),
        ] {
            assert_eq!(resolve(invalid).errors, ["invalid_security_config:sandbox"]);
        }
    }

    #[test]
    fn sandbox_worker_escape_route_head_is_user_only_and_projects_may_choose_person() {
        use crate::config::SandboxWorkerEscapeRoute as Route;

        let resolve = |user: &str, project: Option<&str>| {
            let mut tiers = vec![tier("user", user)];
            tiers.extend(project.map(|project| tier("project", project)));
            let result = resolve_config_for_harness(&tiers, Some(&Harness::Opencode));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            let drops: Vec<_> = result
                .dropped
                .iter()
                .filter(|drop| drop.key == "sandbox.worker_escape_route")
                .map(|drop| drop.tier.clone())
                .collect();
            (result.config.sandbox.worker_escape_route, drops)
        };
        assert_eq!(resolve("{}", None), (Route::Person, vec![]));
        let head = r#"{"sandbox":{"worker_escape_route":"head"}}"#;
        let person = r#"{"sandbox":{"worker_escape_route":"person"}}"#;
        assert_eq!(resolve(head, None), (Route::Head, vec![]));
        // A project can never choose the head, whatever the user picked.
        assert_eq!(
            resolve("{}", Some(head)),
            (Route::Person, vec!["project".into()])
        );
        assert_eq!(
            resolve(head, Some(head)),
            (Route::Head, vec!["project".into()])
        );
        // A project can send its workers' escapes straight to the person.
        assert_eq!(resolve(head, Some(person)), (Route::Person, vec![]));
        // Per-harness copies are not read; the user sets it once at the top level.
        let user_override =
            r#"{"harnesses":{"opencode":{"sandbox":{"worker_escape_route":"head"}}}}"#;
        assert_eq!(
            resolve(user_override, None),
            (Route::Person, vec!["user".into()])
        );
    }

    #[test]
    fn card_check_is_read_and_changes_nothing() {
        let harness = Some(&Harness::Opencode);
        let resolve = |old_key: bool| {
            let with_key = |mut doc: serde_json::Value, value: &str| {
                if old_key {
                    let key = serde_json::json!({"card_check": value});
                    doc["harnesses"]["opencode"]["approvals"] = key.clone();
                    doc["approvals"] = key;
                }
                doc.to_string()
            };
            let user = serde_json::json!({
                "sandbox": {"escape": "allow"},
                "harnesses": {"opencode": {"bash": {"compress": false}}},
            });
            let project = serde_json::json!({
                "format_on_edit": true,
                "harnesses": {"opencode": {"bash": {"background": false}}},
            });
            let result = resolve_config_for_harness(
                &[
                    tier("user", &with_key(user, "tap_and_check")),
                    tier("project", &with_key(project, "tap")),
                ],
                harness,
            );
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert!(result.dropped.is_empty(), "{:?}", result.dropped);
            assert!(result.warnings.is_empty(), "{:?}", result.warnings);
            result.config
        };
        let config = resolve(true);
        assert_eq!(config.sandbox.escape, crate::config::SandboxEscape::Allow);
        assert!(!config.experimental_bash_compress);
        assert!(config.format_on_edit);
        assert_eq!(
            serde_json::to_value(config).unwrap(),
            serde_json::to_value(resolve(false)).unwrap()
        );
    }

    #[test]
    fn malformed_card_check_is_rejected() {
        for (text, diagnostic) in [
            (
                r#"{"approvals":{"card_check":"unknown"}}"#,
                "invalid_security_config:approvals",
            ),
            (
                r#"{"harnesses":{"opencode":{"approvals":{"card_check":"unknown"}}}}"#,
                "invalid_security_config:harnesses.opencode.approvals",
            ),
        ] {
            let result =
                resolve_config_for_harness(&[tier("user", text)], Some(&Harness::Opencode));
            assert_eq!(result.errors, [diagnostic]);
        }
    }

    #[test]
    fn project_safe_bash_drops_project_filters() {
        let raw: RawBashFeatures = serde_json::from_str(r#"{"project_filters":"always"}"#).unwrap();
        assert_eq!(project_safe_bash(Some(raw)).unwrap().project_filters, None);
    }

    #[test]
    fn config_text_overrides_only_resolve_from_the_user_base() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"dev":{"text_overrides":{"bench":"user.json"}}}"#,
            ),
            tier(
                "project",
                r#"{"dev":{"text_overrides":{"bench":"project.json","other":"other.json"}}}"#,
            ),
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.config.text_overrides,
            BTreeMap::from([("bench".into(), PathBuf::from("user.json"))])
        );
        assert!(result.dropped.iter().any(|drop| drop.tier == "project"
            && drop.key == "dev.text_overrides"
            && drop.reason == USER_ONLY_REASON));
    }

    #[test]
    fn lsp_install_settings_are_user_only_and_reset_on_removal() {
        let project = tier(
            "project",
            r#"{"lsp": {
                "auto_install": false, "grace_days": 2,
                "versions": {"clangd/clangd": "v9"}, "disabled": ["YAML"], "python": "ty"
            }}"#,
        );
        let mut config = resolve_config(&[
            tier(
                "user",
                r#"{"lsp": {
                    "auto_install": false, "grace_days": 14,
                    "versions": {"typescript": "5.9.3", "clangd/clangd": "v22"},
                    "disabled": [" TypeScript "]
                }}"#,
            ),
            project.clone(),
        ])
        .config;
        assert!(!config.lsp_auto_install);
        assert_eq!(config.lsp_grace_days, 14);
        assert_eq!(
            config.lsp_versions,
            HashMap::from([
                ("typescript".into(), "5.9.3".into()),
                ("clangd/clangd".into(), "v22".into()),
            ])
        );
        assert_eq!(
            config.lsp_install_disabled,
            std::collections::HashSet::from(["typescript".into()])
        );
        assert!(config.disabled_lsp.contains("python"));

        // The serialized configure shape is shared with plugins, which do not
        // provide the Rust installer's settings.
        let serialized = serde_json::to_value(&config).unwrap();
        for key in [
            "lsp_auto_install",
            "lsp_grace_days",
            "lsp_versions",
            "lsp_install_disabled",
        ] {
            assert!(
                serialized.get(key).is_none(),
                "unexpected configure key {key}"
            );
        }
        let round_trip: Config = serde_json::from_value(serialized).unwrap();
        assert!(round_trip.lsp_auto_install);
        assert_eq!(round_trip.lsp_grace_days, 7);

        resolve_config_onto(&[project], &mut config);
        assert!(config.lsp_auto_install);
        assert_eq!(config.lsp_grace_days, 7);
        assert!(config.lsp_versions.is_empty());
        assert!(config.lsp_install_disabled.is_empty());
        assert!(config.disabled_lsp.contains("python"));
    }

    #[test]
    fn disabled_tools_resolve_into_runtime_config() {
        let result = resolve_config(&[tier(
            "user",
            r#"{ "disabled_tools": ["aft_zoom", "aft_search"] }"#,
        )]);
        assert!(result
            .config
            .disabled_tools
            .iter()
            .any(|tool| tool == "aft_zoom"));
        assert!(result
            .config
            .disabled_tools
            .iter()
            .any(|tool| tool == "aft_search"));
    }

    #[test]
    fn runner_sessions_ignore_disabled_tools_but_plugins_keep_them() {
        let tiers = [
            tier("user", r#"{ "disabled_tools": ["read", "aft_search"] }"#),
            tier("project", r#"{ "disabled_tools": ["aft_zoom"] }"#),
        ];
        for tiers in [&[][..], &tiers[..]] {
            let runner = resolve_config_for_harness(tiers, Some(&Harness::Runner));
            assert!(runner.errors.is_empty(), "{:?}", runner.errors);
            assert!(runner.config.disabled_tools.is_empty(), "{}", tiers.len());
            assert!(runner.config.aft_search_registered);
            assert!(runner.config.read_slot_survives());
        }
        for harness in [Harness::Opencode, Harness::Pi] {
            let plugin = resolve_config_for_harness(&tiers, Some(&harness));
            assert_eq!(
                plugin.config.disabled_tools,
                ["aft_search", "aft_zoom", "read"],
                "{harness:?}"
            );
            assert!(!plugin.config.aft_search_registered);
            let default = resolve_config_for_harness(&[], Some(&harness));
            assert_eq!(default.config.disabled_tools, ["aft_delete", "aft_move"]);
        }
    }

    #[test]
    fn project_empty_disabled_list_preserves_explicit_presence() {
        let result = resolve_config(&[
            tier("user", r#"{ "disabled_tools": [] }"#),
            tier("project", r#"{ "disabled_tools": [] }"#),
        ]);
        assert!(result.config.disabled_tools.is_empty());

        // The absent-base default applies to the user base only (no user file
        // behaves like `{}`); an empty project list adds nothing to it.
        let project_only = resolve_config(&[tier("project", r#"{ "disabled_tools": [] }"#)]);
        assert_eq!(
            project_only.config.disabled_tools,
            ["aft_delete", "aft_move"]
        );

        let user_empty_project_zoom = resolve_config(&[
            tier("user", r#"{ "disabled_tools": [] }"#),
            tier("project", r#"{ "disabled_tools": ["aft_zoom"] }"#),
        ]);
        assert_eq!(user_empty_project_zoom.config.disabled_tools, ["aft_zoom"]);

        for doc in [None, Some("{}")] {
            let tiers: Vec<ConfigTier> = doc.map(|doc| tier("user", doc)).into_iter().collect();
            assert_eq!(
                resolve_config(&tiers).config.disabled_tools,
                ["aft_delete", "aft_move"]
            );
        }
        let search_only =
            resolve_config(&[tier("user", r#"{ "disabled_tools": ["aft_search"] }"#)]);
        assert_eq!(search_only.config.disabled_tools, ["aft_search"]);
        assert!(!search_only.config.aft_search_registered);
    }

    #[test]
    fn project_disabled_tools_cannot_remove_host_slots() {
        let result = resolve_config(&[
            tier("user", r#"{ "disabled_tools": ["write"] }"#),
            tier(
                "project",
                r#"{ "disabled_tools": ["read", "bash", "aft_safety", "aft_zoom"] }"#,
            ),
        ]);
        assert_eq!(result.config.disabled_tools, ["aft_zoom", "write"]);
        let dropped = drop_keys(&result);
        for key in [
            "disabled_tools.aft_safety",
            "disabled_tools.bash",
            "disabled_tools.read",
        ] {
            assert!(dropped.contains(&key.to_string()), "{key}");
        }
    }

    #[test]
    fn remote_exec_is_user_only_and_a_project_may_only_turn_it_off() {
        assert_eq!(
            resolve_config(&[]).config.remote_exec,
            RemoteExecConfig::default()
        );
        let user = r#"{ "remote_exec": { "enabled": true, "default_demand": "linux" } }"#;
        let on = resolve_config(&[tier("user", user)]).config.remote_exec;
        assert!(on.enabled && !on.project_off);
        assert_eq!(on.default_demand.as_deref(), Some("linux"));

        // A project can neither enable remote runs nor pick their runner.
        let project_on = resolve_config(&[tier(
            "project",
            r#"{ "remote_exec": { "enabled": true, "default_demand": "linux" } }"#,
        )]);
        assert_eq!(project_on.config.remote_exec, RemoteExecConfig::default());
        let dropped = drop_keys(&project_on);
        assert!(dropped.contains(&"remote_exec.enabled".to_string()));
        assert!(dropped.contains(&"remote_exec.default_demand".to_string()));

        // It can turn them off, and the refusal can then name the project.
        let off = resolve_config(&[
            tier("user", user),
            tier("project", r#"{ "remote_exec": { "enabled": false } }"#),
        ]);
        assert!(!off.config.remote_exec.enabled);
        assert!(off.config.remote_exec.project_off);
        assert!(drop_keys(&off).is_empty());
    }

    #[test]
    fn bash_linux_scope_is_user_only_and_defaults_on() {
        assert!(resolve_config(&[]).config.bash.linux_scope);

        let result = resolve_config(&[
            tier("user", r#"{ "bash": { "linux_scope": true } }"#),
            tier("project", r#"{ "bash": { "linux_scope": false } }"#),
        ]);
        assert!(result.config.bash.linux_scope);
        assert!(drop_keys(&result).contains(&"bash.linux_scope".to_string()));
    }

    #[test]
    fn bash_priority_is_user_only_and_defaults_to_normal() {
        use crate::config::CommandPriority::{Low, Normal};
        assert_eq!(resolve_config(&[]).config.bash.priority, Normal);
        for (user, own, other) in [(Low, "low", "normal"), (Normal, "normal", "low")] {
            let mine = format!(r#"{{"bash":{{"priority":"{own}"}}}}"#);
            let theirs = format!(r#"{{"bash":{{"priority":"{other}"}}}}"#);
            let alone = resolve_config(&[tier("user", &mine)]);
            assert_eq!(alone.config.bash.priority, user);
            assert!(drop_keys(&alone).is_empty());
            let result = resolve_config(&[tier("user", &mine), tier("project", &theirs)]);
            assert_eq!(result.config.bash.priority, user);
            assert_eq!(drop_keys(&result), ["bash.priority"]);
            assert_eq!(result.dropped[0].reason, USER_ONLY_REASON);
        }
        for value in ["low", "normal"] {
            let project = format!(r#"{{"bash":{{"priority":"{value}"}}}}"#);
            let result = resolve_config(&[tier("project", &project)]);
            assert_eq!(result.config.bash.priority, Normal);
        }
    }

    #[test]
    fn bash_match_unreadable_text_is_user_only() {
        let user = tier("user", r#"{"bash":{"match_unreadable_text":true}}"#);
        assert!(drop_keys(&resolve_config(&[user])).is_empty());
        for value in [true, false] {
            let project = format!(r#"{{"bash":{{"match_unreadable_text":{value}}}}}"#);
            let result = resolve_config(&[tier("project", &project)]);
            assert_eq!(drop_keys(&result), ["bash.match_unreadable_text"]);
            assert_eq!(result.dropped[0].reason, USER_ONLY_REASON);

            let raw: RawBashFeatures =
                serde_json::from_str(&format!(r#"{{"match_unreadable_text":{value}}}"#)).unwrap();
            assert_eq!(raw.match_unreadable_text, Some(value));
            let safe = project_safe_bash(Some(raw)).unwrap();
            assert_eq!(safe.match_unreadable_text, None);
        }
    }

    #[test]
    fn task_scope_config_contract() {
        let direct = crate::config::BashConfig::default();
        assert!(direct.linux_scope);
        assert_eq!(direct.linux_scope_max_runtime_secs, 86_400);
        let defaults = resolve_config(&[]).config.bash;
        assert!(defaults.linux_scope);
        assert_eq!(defaults.linux_scope_max_runtime_secs, 86_400);
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"bash":{"linux_scope":false,"linux_scope_max_runtime_secs":7200}}"#,
            ),
            tier(
                "project",
                r#"{"bash":{"linux_scope":true,"linux_scope_max_runtime_secs":1}}"#,
            ),
        ]);
        assert!(!result.config.bash.linux_scope);
        assert_eq!(result.config.bash.linux_scope_max_runtime_secs, 7200);
        assert!(drop_keys(&result).contains(&"bash.linux_scope_max_runtime_secs".into()));
        for value in ["0", "-1", "1.5", "4294967296", "true", "\"86400\""] {
            let text = format!("{{\"linux_scope_max_runtime_secs\":{value}}}");
            let error = serde_json::from_str::<RawBashFeatures>(&text).unwrap_err();
            assert!(error.to_string().contains("linux_scope_max_runtime_secs"));
        }
    }

    #[test]
    fn privacy_disclaim_project_only_tightens_and_reports_weakening() {
        assert!(!resolve_config(&[]).config.bash.disclaim_privacy);
        for user in [false, true] {
            for project in [false, true] {
                let result = resolve_config(&[
                    tier(
                        "user",
                        &format!(r#"{{"bash":{{"disclaim_privacy":{user}}}}}"#),
                    ),
                    tier(
                        "project",
                        &format!(r#"{{"bash":{{"disclaim_privacy":{project}}}}}"#),
                    ),
                ]);
                assert_eq!(result.config.bash.disclaim_privacy, user || project);
                assert_eq!(
                    drop_keys(&result).contains(&"bash.disclaim_privacy".to_string()),
                    !project
                );
            }
        }
    }

    #[test]
    fn config_resolve_bash_ladder_and_merge_parity() {
        let true_result = resolve_config(&[tier("user", r#"{ "bash": true }"#)]);
        assert!(true_result.config.experimental_bash_rewrite);
        assert!(true_result.config.experimental_bash_compress);
        assert!(true_result.config.experimental_bash_background);

        let false_result = resolve_config(&[tier("user", r#"{ "bash": false }"#)]);
        assert!(!false_result.config.bash.enabled);
        assert!(!false_result.config.experimental_bash_rewrite);
        assert!(!false_result.config.experimental_bash_compress);
        assert!(!false_result.config.experimental_bash_background);

        let object_default_result = resolve_config(&[tier("user", r#"{ "bash": {} }"#)]);
        assert!(object_default_result.config.experimental_bash_rewrite);
        assert!(object_default_result.config.experimental_bash_compress);
        assert!(object_default_result.config.experimental_bash_background);

        let object_partial_result =
            resolve_config(&[tier("user", r#"{ "bash": { "compress": false } }"#)]);
        assert!(object_partial_result.config.experimental_bash_rewrite);
        assert!(!object_partial_result.config.experimental_bash_compress);
        assert!(object_partial_result.config.experimental_bash_background);

        let surface_default_result = resolve_config(&[tier("user", r#"{}"#)]);
        assert!(surface_default_result.config.experimental_bash_rewrite);
        assert!(surface_default_result.config.experimental_bash_compress);
        assert!(surface_default_result.config.experimental_bash_background);
        assert!(!false_result.config.bash.enabled);
        assert!(true_result.config.bash.enabled);
        assert!(object_default_result.config.bash.enabled);
        let explicit_off = resolve_config(&[tier("user", r#"{ "bash": { "enabled": false } }"#)]);
        assert!(!explicit_off.config.bash.enabled);
        assert!(explicit_off.config.experimental_bash_rewrite);
        assert_eq!(false_result.config.bash, explicit_off.config.bash);

        let merged_result = resolve_config(&[
            tier("user", r#"{ "bash": true }"#),
            tier("project", r#"{ "bash": { "compress": false } }"#),
        ]);
        assert!(merged_result.config.experimental_bash_rewrite);
        assert!(!merged_result.config.experimental_bash_compress);
        assert!(merged_result.config.experimental_bash_background);

        let false_then_object_result = resolve_config(&[
            tier("user", r#"{ "bash": false }"#),
            tier("project", r#"{ "bash": { "compress": true } }"#),
        ]);
        assert!(!false_then_object_result.config.bash.enabled);
        assert!(!false_then_object_result.config.experimental_bash_rewrite);
        assert!(false_then_object_result.config.experimental_bash_compress);
        assert!(!false_then_object_result.config.experimental_bash_background);
    }

    #[test]
    fn settings_shapes_project_bash_true_cannot_reenable_user_gate() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{"bash":{"enabled":false,"rewrite":false,"compress":false,"background":false}}"#,
            ),
            tier("project", r#"{"bash":true}"#),
        ]);
        assert!(result.errors.is_empty());
        assert!(!result.config.bash.enabled);
        assert!(result.config.experimental_bash_rewrite);
        assert!(result.config.experimental_bash_compress);
        assert!(result.config.experimental_bash_background);
    }

    #[test]
    fn config_resolve_bash_foreground_wait_clamps_to_floor() {
        let Ok((raw, _)) = parse_tier(
            &tier(
                "user",
                r#"{ "bash": { "foreground_wait_window_ms": 1, "subagent_background": true } }"#,
            ),
            None,
            &mut Vec::new(),
            &mut Vec::new(),
        ) else {
            panic!("test tier should parse");
        };
        let mut warnings = Vec::new();
        let bash = resolve_bash_config(&raw, &mut warnings);

        assert_eq!(
            bash.foreground_wait_window_ms,
            FOREGROUND_WAIT_WINDOW_MIN_MS
        );
        assert!(bash.subagent_background);

        let result = resolve_config(&[tier(
            "user",
            r#"{ "bash": { "foreground_wait_window_ms": 1 } }"#,
        )]);
        assert_eq!(
            result.config.foreground_wait_window_ms,
            FOREGROUND_WAIT_WINDOW_MIN_MS
        );

        // Unset → the default wait-window (matches the plugin's
        // FOREGROUND_WAIT_WINDOW_DEFAULT_MS = 15_000). This locks the default,
        // not just the floor, so a future edit can't silently shorten the
        // server-side promotion window once the plugin orchestrates through Rust.
        let defaulted = resolve_config(&[tier("user", r#"{ "bash": true }"#)]);
        assert_eq!(
            defaulted.config.foreground_wait_window_ms,
            FOREGROUND_WAIT_WINDOW_DEFAULT_MS
        );
        assert_eq!(FOREGROUND_WAIT_WINDOW_DEFAULT_MS, 15_000);
    }

    #[test]
    fn config_resolve_partial_parse_drops_invalid_section_and_keeps_valid_sections() {
        let result = resolve_config(&[tier(
            "user",
            r#"{
              "semantic": { "timeout_ms": 0 },
              "indexes": { "trigram": true },
              "format_on_edit": false
            }"#,
        )]);

        assert!(result.config.indexes.trigram);
        assert!(!result.config.format_on_edit);
        assert_eq!(result.config.semantic, SemanticBackendConfig::default());
        assert!(result.dropped.is_empty());
    }

    #[test]
    fn config_resolve_unrelated_unknown_user_key_keeps_lenient_defaults() {
        let result = resolve_config(&[tier(
            "user",
            r#"{ "not_a_real_key": true, "indexes": { "trigram": true } }"#,
        )]);

        assert!(result.config.indexes.trigram);
        assert!(result.dropped.is_empty());
        assert!(result.errors.is_empty(), "{result:?}");
        assert!(result.config.cache_config_unknown.is_none());
    }

    #[test]
    fn resolve_config_onto_resets_core_fields_no_cross_bind_inheritance() {
        // Cross-bind escalation regression: a first (trusted) bind sets a
        // capability field; a second bind that omits it must NOT inherit it.
        // This is the configure-path entry (seeded from a prior config), where
        // reset-onto-default — unlike the old overlay — makes the resolved core
        // config a pure function of the CURRENT bind's tiers.
        let mut config = Config::default();

        // Bind 1 (trusted user tier) sets url_fetch_allow_private + a custom LSP
        // server + file_access.outside_project.
        let dropped1 = resolve_config_onto(
            &[tier(
                "user",
                r#"{
                  "url_fetch_allow_private": true,
                  "file_access": {"outside_project": "refuse"},
                  "lsp": { "servers": { "rust": { "extensions": [".rs"], "binary": "rust-analyzer" } } }
                }"#,
            )],
            &mut config,
        );
        assert!(dropped1.is_empty());
        assert!(config.url_fetch_allow_private);
        assert_eq!(config.file_access.outside_project, OutsideProject::Refuse);
        assert_eq!(config.lsp_servers.len(), 1);

        // Bind 2 omits all three. With reset semantics they return to DEFAULT —
        // the second bind cannot inherit the first bind's capabilities.
        let _ = resolve_config_onto(
            &[tier("user", r#"{ "indexes": { "trigram": true } }"#)],
            &mut config,
        );
        assert!(
            !config.url_fetch_allow_private,
            "url_fetch_allow_private must reset to default, not inherit prior bind"
        );
        assert!(
            config.file_access.outside_project == OutsideProject::AskToChange,
            "file_access.outside_project must reset to default"
        );
        assert!(
            config.lsp_servers.is_empty(),
            "lsp_servers must reset to default, not inherit prior bind's custom server"
        );
        assert!(
            config.indexes.trigram,
            "this bind's own field still applies"
        );
    }

    #[test]
    fn resolve_config_onto_empty_tiers_resets_to_default() {
        // The empty-tier path must still reset (it routes through the same
        // always-run resolution in handle_configure). A bind with no tiers after
        // a privileged bind must drop the privileged config.
        let mut config = Config::default();
        let _ = resolve_config_onto(
            &[tier("user", r#"{ "url_fetch_allow_private": true }"#)],
            &mut config,
        );
        assert!(config.url_fetch_allow_private);

        let _ = resolve_config_onto(&[], &mut config);
        assert!(
            !config.url_fetch_allow_private,
            "empty-tier bind must reset core config to default"
        );
    }

    #[test]
    fn resolve_config_onto_preserves_process_state_fields() {
        // Process-state fields (not part of RawAftConfig) are carried across the
        // reset so plugin-mode behavior is unchanged (the plugin re-sends them
        // via flat configure params right after this call).
        let mut config = Config {
            storage_dir: Some(std::path::PathBuf::from("/tmp/aft-store")),
            bash_permissions: true,
            project_root: Some(std::path::PathBuf::from("/tmp/proj")),
            ..Default::default()
        };

        let _ = resolve_config_onto(
            &[tier("user", r#"{ "indexes": { "trigram": true } }"#)],
            &mut config,
        );

        assert_eq!(
            config.storage_dir,
            Some(std::path::PathBuf::from("/tmp/aft-store"))
        );
        assert!(config.bash_permissions);
        assert_eq!(
            config.project_root,
            Some(std::path::PathBuf::from("/tmp/proj"))
        );
        assert!(config.indexes.trigram);
    }

    #[test]
    fn index_roots_are_user_only_normalized_and_validate_before_resolution() {
        let result = resolve_config(&[tier(
            "user",
            r#"{
              "index": {
                "roots": [{
                  "path": "~/.aft-standing-root",
                  "indexes": ["semantic", "callgraph"],
                  "future_field": true
                }]
              }
            }"#,
        )]);
        assert_eq!(result.config.index.roots.len(), 1);
        assert_eq!(result.config.index.roots[0].path, "~/.aft-standing-root");
        assert_eq!(
            result.config.index.roots[0].indexes,
            vec![IndexKind::Search, IndexKind::Semantic, IndexKind::Callgraph]
        );
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.code == "index_dependency_closure"));
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.code == "unknown_index_root_field"));

        for invalid in [
            r#"{ "index": { "roots": [{ "path": "relative", "indexes": ["search"] }] } }"#,
            r#"{ "index": { "roots": [{ "path": "~/a", "indexes": [] }] } }"#,
            r#"{ "index": { "roots": [{ "path": "~/a", "indexes": ["search", "search"] }] } }"#,
            r#"{ "index": { "roots": [{ "path": "~/a", "indexes": ["unknown"] }] } }"#,
        ] {
            let invalid = resolve_config(&[tier("user", invalid)]);
            assert!(invalid.config.index.roots.is_empty());
            let warning = invalid
                .warnings
                .iter()
                .find(|warning| warning.code == "invalid_index_roots")
                .expect("invalid standing roots must be named");
            assert!(warning.message.contains("index.roots"));
        }
    }

    #[test]
    fn index_roots_project_and_mcp_tiers_are_rejected_at_the_trust_boundary() {
        let result = resolve_config(&[
            tier(
                "user",
                r#"{ "index": { "roots": [{ "path": "~/user", "indexes": ["search"] }] } }"#,
            ),
            tier(
                "project",
                r#"{ "index": { "roots": [{ "path": "~/project", "indexes": ["semantic"] }] } }"#,
            ),
            tier(
                "mcp:untrusted",
                r#"{ "index": { "roots": [{ "path": "~/mcp", "indexes": ["callgraph"] }] } }"#,
            ),
        ]);
        assert_eq!(result.config.index.roots[0].path, "~/user");
        assert_eq!(
            result
                .dropped
                .iter()
                .filter(|dropped| dropped.key == "index.roots")
                .map(|dropped| dropped.tier.as_str())
                .collect::<Vec<_>>(),
            vec!["project", "mcp:untrusted"]
        );
    }

    #[test]
    fn config_resolve_jsonc_comments_and_trailing_commas_parse() {
        let result = resolve_config(&[tier(
            "user",
            r#"{
              // line comment
              "indexes": { "trigram": true },
              "formatter": {
                "rust": "rustfmt", /* block comment */
              },
            }"#,
        )]);

        assert!(result.config.indexes.trigram);
        assert_eq!(
            result.config.formatter.get("rust").map(String::as_str),
            Some("rustfmt")
        );
    }

    fn external_access_ask(user: Option<bool>, project: Option<bool>) -> Option<bool> {
        let block = |value: Option<bool>| {
            value.map(|ask| RawPi {
                external_access_ask: Some(ask),
                ..RawPi::default()
            })
        };
        merge_pi_config(block(user), block(project)).and_then(|pi| pi.external_access_ask)
    }

    /// A repository must not silence the outside-access prompt for the user:
    /// a project may turn it on, never off.
    #[test]
    fn project_tier_may_only_turn_the_outside_access_prompt_on() {
        assert_eq!(external_access_ask(Some(true), Some(false)), Some(true));
        assert_eq!(external_access_ask(None, Some(false)), None);
        assert_eq!(external_access_ask(Some(false), Some(true)), Some(true));
        assert_eq!(external_access_ask(Some(false), None), Some(false));

        let result = resolve_config(&[
            tier("user", r#"{ "pi": { "external_access_ask": true } }"#),
            tier("project", r#"{ "pi": { "external_access_ask": false } }"#),
        ]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(drop_keys(&result), vec!["pi.external_access_ask"]);

        let result = resolve_config(&[
            tier("user", r#"{ "pi": { "external_access_ask": false } }"#),
            tier("project", r#"{ "pi": { "external_access_ask": true } }"#),
        ]);
        assert!(drop_keys(&result).is_empty(), "{:?}", result.dropped);
    }
}
