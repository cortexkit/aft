//! Text and layout that only the CortexKit Settings page uses. The editor
//! schema the plugins ship keeps its own descriptions.

/// Settings page descriptions that replace the editor schema's text. The page
/// shows each default and the choice names itself, so this text leaves them out.
pub(super) const DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "format_on_edit",
        "Format each file with its language's formatter after an agent edits it.",
    ),
    (
        "type_checker_timeout_secs",
        "Stop a type checker that runs longer than this many seconds.",
    ),
    (
        "validate_on_edit",
        "Check each file after an agent edits it. When this isn't set, AFT runs no extra check.",
    ),
    (
        "indexes.callgraph",
        "Build an index of which functions call which, for the call graph tool and search.",
    ),
    (
        "github.read",
        "Let agents read issues and pull requests through AFT. Turning on comment posting also turns this on.",
    ),
    (
        "inspect.duplicates",
        "Settings for the duplicate code check.",
    ),
    (
        "lsp.servers",
        "Add language servers of your own, each under a name you choose.",
    ),
    (
        "lsp.python",
        "Choose the Python language server. Automatic uses Pyright while ty is experimental.",
    ),
    (
        "bash.rewrite",
        "Run common commands such as cat, grep, find and ls through AFT's own tools, for faster and shorter output.",
    ),
    (
        "bash.long_running_reminder_interval_ms",
        "Remind the agent this often, in milliseconds, that a background command is still running.",
    ),
    (
        "sandbox.profile.worker",
        "Choose how strictly AFT limits the shell commands of workers.",
    ),
    (
        "sandbox.escape",
        "Choose whether a Fonso needs your approval to run a command outside its sandbox. Workers always need it, except for programs that you always allow in this project.",
    ),
    ("secrets", "Choose how a Fonso's commands use your sign-ins."),
    ("secrets.local", "Cards for sudo, SSH and Git sign-ins."),
    (
        "secrets.local.enabled",
        "When a command needs your password for sudo, your SSH key or your Git login, a card asks you. The command uses it, and the Fonso never sees it. On Windows there is no card for sudo. If the sandbox is off, a command can also use your SSH keys without a card.",
    ),
    (
        "approvals.card_check",
        "Choose whether you verify it's you when you approve file access, a Bash command, a folder request from another computer, or a request to leave the sandbox. This setting does not change prompts from your coding app or approvals for secrets.",
    ),
    (
        "bash.project_filters",
        "Choose whether AFT uses every project's own output filters, even if you haven't approved that project's settings. This setting has no effect when Bash output compression is off.",
    ),
    (
        "shell.env_provider.kind",
        "Choose the program that loads the environment: mise, direnv (not on Windows) or your own command.",
    ),
    (
        "bash.memory_limit_mib",
        "Limit the RAM, in MiB, that each local shell command can use.",
    ),
    (
        "lsp.diagnostics_on_edit",
        "After each edit, wait for language servers to report errors in the file.",
    ),
    (
        "shell.env_provider",
        "Load each project's environment variables before shell commands run.",
    ),
    (
        "semantic.backend",
        "Choose the embedding provider for search by meaning.",
    ),
    ("search.rerank.backend", "Choose the reranking provider."),
    (
        "search.rerank",
        "Reorder the top search results with a ranking model.",
    ),
    (
        "semantic.api_key",
        "Name the CortexKit vault credential for the embedding provider using a {vault:<credential id>} reference.",
    ),
    (
        "search.rerank.api_key",
        "Name the CortexKit vault credential for the remote reranking server using a {vault:<credential id>} reference.",
    ),
    (
        "memory",
        "Choose Lean to use less RAM with slower builds, or Balanced. When nothing is chosen, AFT decides by how much RAM this computer has.",
    ),
    (
        "backup",
        "Set how AFT keeps earlier versions of the files that agents change.",
    ),
    (
        "harnesses",
        "Override settings for one app only, such as OpenCode or Pi.",
    ),
    (
        "restrict_to_project_root",
        "An older name for \"Access outside the project\". When on, AFT's file tools refuse every path outside the project.",
    ),
    (
        "bash.subagent_background",
        "Let workers run shell commands in the background.",
    ),
    (
        "bash.worker_wait_max_ms",
        "Set the longest time, in milliseconds, that a worker waits on one command before it gets control back.",
    ),
    (
        "lsp.idle_shutdown",
        "Stop language servers that sit idle, to free RAM.",
    ),
    (
        "lsp.worker_rust_analyzers",
        "Set the most rust-analyzer processes that workers can run at once.",
    ),
    (
        "idle",
        "Set how long AFT keeps index data for folders and checkouts that no chat is using.",
    ),
    (
        "idle.root_ttl_minutes",
        "Free a folder's search indexes from RAM after this many minutes without tool use.",
    ),
    (
        "index",
        "Keep search indexes for folders that you choose, even when no chat is open in them.",
    ),
    (
        "sandbox.profile",
        "Choose one sandbox level for Fonsos and one for workers.",
    ),
    (
        "sandbox.profile.head",
        "Choose how strictly AFT limits a Fonso's shell commands.",
    ),
    (
        "sandbox.close_cortexkit_data",
        "When on, file tools refuse every path in the CortexKit data folder. An agent can still read its own command output, worker checkouts and the staging folder.",
    ),
    (
        "semantic",
        "Choose the service that powers search by meaning, and how AFT connects to it.",
    ),
    (
        "semantic.max_files",
        "Set the most project files that search by meaning indexes.",
    ),
    (
        "remote_exec.default_demand",
        "Choose the build server that a remote run uses when the agent names none. For Linux, add ,net to request internet access or ,offline to rule it out; otherwise Remote Builds settings decide.",
    ),
];

/// The JSON pointer of a setting path such as `bash.rewrite`.
pub(super) fn pointer(path: &str) -> String {
    format!("/{}", path.replace('.', "/properties/"))
}

/// Top-level settings in the order the Settings page lists them. Each entry is
/// one step of the page, numbered 10, 20, 30, ...; its members take
/// consecutive numbers from that base. Members named with a section join that
/// section; the others are their own sections or sit under "General".
pub(super) const ORDER: &[(&[&str], Option<&str>)] = &[
    (&["file_access"], None),
    (&["sandbox", "secrets"], None),
    (&["bash"], None),
    (
        &[
            "edit_mode",
            "format_on_edit",
            "formatter",
            "formatter_timeout_secs",
            "validate_on_edit",
            "checker",
            "type_checker_timeout_secs",
        ],
        Some("Edits"),
    ),
    (&["backup"], None),
    (&["github", "git"], None),
    (&["indexes", "search", "semantic"], None),
    (&["inspect", "lsp"], None),
    (
        &["revision_reads", "url_fetch_allow_private", "documents"],
        Some("Tools"),
    ),
    (&["remote_exec", "shell", "index", "gh_shim"], None),
    (&["storage", "durability", "idle", "experimental"], None),
    (&["memory"], None),
];
