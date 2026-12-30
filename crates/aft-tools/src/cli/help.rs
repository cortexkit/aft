use std::ffi::{OsStr, OsString};
use std::fmt::Write;
use std::path::Path;

#[derive(Clone, Copy)]
struct OptionSpec {
    names: &'static [&'static str],
    desc: &'static str,
    value: Option<&'static str>,
    inline: bool,
}

impl OptionSpec {
    const fn flag(names: &'static [&'static str], desc: &'static str) -> Self {
        Self {
            names,
            desc,
            value: None,
            inline: false,
        }
    }

    const fn with_inline(mut self, inline: bool) -> Self {
        self.inline = inline;
        self
    }
}

macro_rules! value {
    ($name:literal, $label:literal, $desc:literal $(, $inline:literal)?) => {
        OptionSpec { value: Some($label), ..OptionSpec::flag(&[$name], $desc) $(.with_inline($inline))? }
    };
}

const HELP: OptionSpec = OptionSpec::flag(&["--help", "-h"], "Show this help.");
const JSON: OptionSpec = OptionSpec::flag(&["--json"], "Print JSON.");

const DOCTOR_DETAILS: &str = "These are the commands that ck doctor runs.\n";

const CLEAN_OLD_DETAILS: &str = "Explicit legacy exception: remove only views/, blobs/, callgraph/, semantic/, index/, symbols/ and inspect/ directly under the resolved, proven AFT storage root (aft.db or its owner marker). Harness folders and durable state are never selected. An active enrolled cache root on a separate device is required. Symlinks, foreign-device domains, nested mounts and hardlinks refuse cleanup. The prompt lists the exact folders and sizes and requires delete, or explicit --yes.
";

pub struct Command {
    pub path: &'static str,
    synopsis: &'static str,
    desc: &'static str,
    options: &'static [OptionSpec],
    operands: Operand,
    json_flag: Option<&'static str>,
    code: i32,
    /// Longer explanation printed after the options, for commands that delete
    /// data and must say exactly what they touch before anyone runs them.
    details: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operand {
    None,
    One(&'static str),
    Roots,
    SandboxTarget,
}

macro_rules! command {
    ($path:literal, $synopsis:literal, $desc:literal $(, $field:ident: $arg:expr)* $(,)?) => {
        Command { $($field: $arg,)* ..Command::new($path, $synopsis, $desc) }
    };
}

impl Command {
    const fn new(path: &'static str, synopsis: &'static str, desc: &'static str) -> Self {
        Self {
            path,
            synopsis,
            desc,
            options: &[],
            operands: Operand::None,
            json_flag: None,
            code: 2,
            details: "",
        }
    }

    pub fn synopsis(&self) -> String {
        format!("Usage: {} {}", self.name(), self.synopsis)
            .trim_end()
            .to_owned()
    }

    fn name(&self) -> String {
        if self.path.is_empty() {
            "aft".into()
        } else {
            format!("aft {}", self.path)
        }
    }

    fn children(&self) -> impl Iterator<Item = &Command> {
        COMMANDS
            .iter()
            .filter(|command| !command.path.is_empty() && parent(command.path) == self.path)
    }

    fn option(&self, raw: &str) -> Option<&OptionSpec> {
        let name = option_name(raw);
        self.options.iter().find(|option| {
            option.names.contains(&name)
                && (raw == name || (name.starts_with("--") && option.inline))
        })
    }

    fn usage(&self) -> String {
        let mut text = String::new();
        if self.path.is_empty() {
            text.push_str("AFT — Agent Foundational Toolkit\n\n");
        }
        let _ = writeln!(text, "{}\n\n{}", self.synopsis(), self.desc);
        if self.path == "--version" {
            text.push_str("Alias: -V\n");
        }
        if self.path == "--subc" {
            text.push_str("Also accepts --subc=<connection-file>.\n");
        }
        if self.children().next().is_some() {
            text.push_str("\nCommands:\n");
            for child in self.children() {
                let name = child.path.rsplit(' ').next().unwrap_or(child.path);
                let label = match child.path {
                    "--version" => "--version, -V",
                    "--subc" => "--subc <connection-file>",
                    _ => name,
                };
                let _ = writeln!(text, "  {label}  {}", child.desc);
            }
        }
        text.push_str("\nOptions:\n");
        for option in self.options.iter().chain([&HELP]) {
            let _ = write!(text, "  {}", option.names.join(", "));
            if let Some(value) = option.value {
                let _ = write!(text, " <{value}>");
                if option.inline {
                    let _ = write!(text, " (or {}=<{value}>)", option.names[0]);
                }
            }
            let _ = writeln!(text, "  {}", option.desc);
        }
        if !self.details.is_empty() {
            let _ = write!(text, "\n{}", self.details);
        }
        text
    }
}

pub const COMMANDS: &[Command] = &[
    command!(
        "",
        "[<command>] [--help|-h]",
        "Start AFT from a harness plugin or attach it to the CortexKit daemon."
    ),
    command!("--version", "[--help|-h]", "Print the version."),
    command!(
        "--causes",
        "[--help|-h]",
        "Print AFT's list of causes as JSON."
    ),
    command!(
        "--formats",
        "[--help|-h]",
        "Print the highest readable storage format versions as JSON."
    ),
    command!(
        "--manifest",
        "[--help|-h]",
        "Print AFT's daemon registration manifest as JSON."
    ),
    command!("--subc", "<connection-file> [--help|-h]", "Attach AFT to the CortexKit daemon.", operands: Operand::One("--subc")),
    command!("--probe-login-shell-path", "<cache-file> [--help|-h]", "Read PATH from a login shell and save it to a cache file.", operands: Operand::One("--probe-login-shell-path")),
    command!("setup", "(--plan | --answers <file|-> | --yes) [options]", "Show the feature plan or save your base choices.", options: &[
        OptionSpec::flag(&["--plan"], "Print the feature plan as JSON without writing it.").with_inline(true),
        OptionSpec::flag(&["--yes", "-y"], "Save the proposed feature defaults without prompting.").with_inline(true),
        value!("--answers", "file|-", "Read feature choices from a file or from standard input (-).", true),
        value!("--harness", "opencode|pi|omp", "Select a harness.", true),
        value!("--plan-version", "version", "Require a specific feature plan version.", true),
        OptionSpec::flag(&["--no-load-warnings"], "Do not repeat configuration load warnings.").with_inline(true),
    ], json_flag: Some("--plan")),
    command!(
        "doctor",
        "<manifest|check|fix> [--help|-h]",
        "Check AFT for problems or apply a fix.",
        details: DOCTOR_DETAILS,
    ),
    command!("doctor check", "[--full] --json", "Check AFT for problems.", options: &[
        OptionSpec::flag(&["--json"], "Print the problems found as JSON."),
        OptionSpec::flag(&["--full"], "Run a full check instead of the default quick check."),
    ], details: DOCTOR_DETAILS),
    command!("doctor fix", "<id> --digest <sha256:…> [--full]", "Apply a fix that check offered.", options: &[
        value!("--digest", "sha256:…", "Use the digest of the selected fix plan."),
        OptionSpec::flag(&["--full"], "Recheck in full mode before fixing."),
    ], details: DOCTOR_DETAILS),
    command!(
        "doctor manifest",
        "[--help|-h]",
        "Print the module manifest.",
        details: DOCTOR_DETAILS,
    ),
    command!(
        "fix-config",
        "[--help|-h]",
        "Repair retired configuration keys and inactive caches."
    ),
    command!("index", "[--help|-h]", "Build a one-shot snapshot of configured standing index roots.", code: 1),
    command!("warmup", "--root <absolute-path> [options]", "Warm indexes for a repository.", options: &[
        value!("--root", "absolute-path", "Select the repository to warm."),
        value!("--only", "areas", "Warm only these comma-separated areas: search, semantic, callgraph."),
        value!("--timeout", "ms", "Set the time limit in milliseconds."),
        OptionSpec::flag(&["--quiet"], "Hide progress output."),
        OptionSpec::flag(&["--force"], "Ignore file-count limits."),
    ]),
    command!("profile", "[--memory | --writes] [options]", "Profile the running daemon's CPU, memory, or writes.", options: &[
        value!("--pid", "pid", "Sample a specific process.", true),
        value!("--seconds", "seconds", "Set the CPU sampling duration.", true),
        value!("--dsym", "path", "Use a local debug-symbol file.", true),
        JSON,
        OptionSpec::flag(&["--raw"], "Include the raw CPU sample."),
        OptionSpec::flag(&["--memory"], "Show the daemon's memory census."),
        OptionSpec::flag(&["--writes"], "Show the daemon's writes."),
        value!("--since", "duration", "Limit --writes to a recent window (for example 30s or 10m).", true),
        value!("--root", "path", "Limit --writes to a repository.", true),
        value!("--live", "seconds", "Measure --writes over a live interval.", true),
    ], json_flag: Some("--json")),
    command!("backups", "<command> [--help|-h]", "Manage undo backups."),
    command!("backups purge", "[options]", "Preview or remove undo backups from this computer's undo history. Specify --path, --session, or both.", options: &[
        value!("--path", "file-or-dir", "Select backups for a file or under a directory.", true),
        value!("--session", "id", "Select backups from one session.", true),
        value!("--harness", "name", "Select one harness's backup namespace.", true),
        OptionSpec::flag(&["--yes", "-y"], "Remove backups instead of previewing the removal.").with_inline(true),
        JSON.with_inline(true),
    ], json_flag: Some("--json")),
    command!("cache", "<command> [--help|-h]", "Manage AFT caches."),
    command!("cache clean-old", "[options]", "Remove old caches after moving them to a separate device.", options: &[
        OptionSpec::flag(&["--yes"], "Confirm removal without prompting."),
    ], details: CLEAN_OLD_DETAILS),
    command!("cache clean-local-model", "[options]", "Preview or remove AFT's unused local search model, runtime, and vectors.", options: &[
        OptionSpec::flag(&["--yes"], "Remove instead of previewing the removal."),
        JSON,
    ], json_flag: Some("--json")),
    command!("sandbox-launch", "[options] -- <command> [args...]", "Run a command in a sandbox. Specify exactly one profile source.", options: &[
        value!("--profile-fd", "fd", "Read the sandbox profile from a file descriptor.", true),
        value!("--profile-file", "path", "Read the sandbox profile from a file.", true),
        value!("--profile-json", "json", "Read the sandbox profile from inline JSON."),
        value!("--failure-fd", "fd", "Report a launch failure on a file descriptor."),
        value!("--failure-marker", "path", "Write a marker file if the launch fails.", true),
        value!("--report-file", "path", "Write what the sandbox doesn't enforce to this file, not to the command's output."),
        OptionSpec::flag(&["--remote-strict"], "Require the sandbox backend's strict remote mode."),
        #[cfg(target_os = "linux")]
        OptionSpec::flag(&["--bwrap-inner"], "Internal: run inside bubblewrap's namespace (used by AFT itself)."),
        #[cfg(target_os = "linux")]
        value!("--setup-fd", "fd", "Internal: report setup to the outer launcher (with --bwrap-inner)."),
        #[cfg(target_os = "linux")]
        value!("--keep-fd", "fd", "Internal: pass a descriptor to the command (with --bwrap-inner)."),
        #[cfg(target_os = "linux")]
        value!("--report-fd", "fd", "Internal: write the sandbox report to a descriptor (with --bwrap-inner)."),
        #[cfg(feature = "test-timing-hooks")]
        value!("--test-start-gate", "path", "Wait for the test start gate."),
    ], operands: Operand::SandboxTarget),
    command!(
        "sandbox-launch --support",
        "[--help|-h]",
        "Report sandbox support as JSON."
    ),
    command!("grammar-smoke", "--storage-dir <absolute-directory> [options]", "Check that the Luau grammar can parse a file.", options: &[
        value!("--storage-dir", "absolute-directory", "Use this storage directory."),
        value!("--file", "luau-file", "Parse this file instead of the built-in sample."),
        #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
        OptionSpec::flag(&["--download"], "Download the grammar if needed."),
        #[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
        OptionSpec::flag(&["--parallel"], "Parse --file concurrently to check that the results agree."),
    ], code: 1),
    command!("doctor-disk-space", "[<root> ...] [--help|-h]", "Report free disk space for the given paths as JSON.", operands: Operand::Roots, code: 1),
    command!("doctor-index-pauses", "[--help|-h]", "Report index work paused for low disk space as JSON.", code: 1),
    command!("gh-shim", "[<gh-command> [args...]] [options]", "Run GitHub CLI commands through AFT.", options: &[
        OptionSpec::flag(&["--version"], "Show the upstream GitHub CLI version."),
    ]),
    command!("gh-shim --status", "[options]", "Report GitHub CLI shim status as JSON.", options: &[
        OptionSpec::flag(&["--audit"], "Include the full bypass audit."),
    ]),
    command!(
        "gh-shim --shim-version",
        "[--help|-h]",
        "Report the GitHub CLI shim version and status as JSON."
    ),
];

fn parent(path: &str) -> &str {
    path.rsplit_once(' ').map_or("", |(parent, _)| parent)
}

fn command(path: &str) -> &Command {
    COMMANDS
        .iter()
        .find(|command| command.path == path)
        .expect("command must be registered")
}

pub fn print_usage(path: &str) {
    cortexkit_cli_output::out!("{}", usage_for(path));
}

pub fn usage_for(path: &str) -> String {
    command(path).usage()
}

fn is_help(arg: &OsStr) -> bool {
    HELP.names.iter().any(|name| arg == *name)
}

fn is_version(arg: &OsStr) -> bool {
    arg == "--version" || arg == "-V"
}

fn option_name(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(name, _)| name)
}

fn looks_like_option(arg: &OsStr) -> bool {
    arg != "-" && arg.as_encoded_bytes().starts_with(b"-")
}

fn subc_connection_file(args: &[OsString]) -> Option<&Path> {
    for (index, arg) in args.iter().enumerate() {
        if arg == "--subc" {
            return args
                .get(index + 1)
                .filter(|value| !value.is_empty() && !looks_like_option(value))
                .map(Path::new);
        }
        if let Some(value) = arg.to_str().and_then(|arg| arg.strip_prefix("--subc=")) {
            return (!value.is_empty()).then(|| Path::new(value));
        }
    }
    None
}

pub struct Invocation<'a> {
    level: &'static Command,
    args: &'a [OsString],
    help: bool,
    inline_selector: Option<&'a str>,
    subc_connection_file: Option<&'a Path>,
}

impl<'a> Invocation<'a> {
    // A command launched by the sandbox owns its flags, including help.
    pub fn parse(mut args: &'a [OsString]) -> Self {
        let all_args = args;
        let mut level = command("");
        let mut help = false;
        let mut inline_selector = None;
        loop {
            let first = args.iter().position(|arg| !is_help(arg));
            let next = first.and_then(|index| args[index].to_str());
            let mut selector = next.unwrap_or_default();
            if level.path.is_empty() {
                if selector == "-V" {
                    selector = "--version";
                } else if let Some(value) = selector.strip_prefix("--subc=") {
                    selector = "--subc";
                    inline_selector = Some(value);
                }
            }
            let child = level
                .children()
                .find(|child| child.path.rsplit(' ').next() == Some(selector));
            let (Some(child), Some(index)) = (child, first) else {
                break;
            };
            help |= index > 0;
            args = &args[index + 1..];
            level = child;
        }
        // The daemon appends the connection selector after its module arguments.
        // Do not scan named commands: their arguments belong to those commands.
        let subc_connection_file = if matches!(level.path, "" | "--subc") {
            subc_connection_file(all_args)
        } else {
            None
        };
        if subc_connection_file.is_some() {
            level = command("--subc");
        }
        let owned_len = if level.operands == Operand::SandboxTarget {
            args.iter()
                .position(|arg| arg == "--")
                .unwrap_or(args.len())
        } else {
            args.len()
        };
        help |= args[..owned_len].iter().any(|arg| is_help(arg));
        Self {
            level,
            args,
            help,
            inline_selector,
            subc_connection_file,
        }
    }

    pub fn path(&self) -> &'static str {
        self.level.path
    }

    pub fn is_doctor(&self) -> bool {
        self.path() == "doctor" || self.path().starts_with("doctor ")
    }

    pub fn version_requested(&self) -> bool {
        match self.path() {
            "--version" => true,
            // These commands accepted the native version flags before dispatch.
            // --formats and --probe-login-shell-path ran before that check;
            // the sandbox and GitHub shim own their version arguments.
            "--subc" | "setup" | "fix-config" | "index" | "grammar-smoke" | "backups"
            | "backups purge" | "cache" | "cache clean-old" | "profile" | "warmup" => {
                self.args.iter().any(|arg| is_version(arg))
            }
            _ => false,
        }
    }

    pub fn subc_connection_file(&self) -> Option<&Path> {
        self.subc_connection_file
    }

    pub fn json(&self) -> bool {
        self.level.json_flag.is_some_and(|flag| {
            self.level.options.iter().any(|option| {
                option.names.contains(&flag)
                    && self.args.iter().any(|arg| {
                        arg.to_str().is_some_and(|arg| {
                            arg == flag || (option.inline && option_name(arg) == flag)
                        })
                    })
            })
        })
    }

    pub fn report_error(&self, error: impl std::fmt::Display, usage: bool) {
        let help = format!("{} --help", self.level.name());
        if self.json() {
            let error = error.to_string();
            if usage {
                cortexkit_cli_output::outln!(
                    "{}",
                    serde_json::json!({"error": error, "help": help})
                );
            } else {
                cortexkit_cli_output::outln!("{}", serde_json::json!({"error": error}));
            }
        } else if usage {
            cortexkit_cli_output::errln!("{error}; see {help}");
        } else {
            cortexkit_cli_output::errln!("{error}");
        }
    }

    /// Help and structural argument validation run before any command startup.
    pub fn early_exit(&self) -> Option<i32> {
        if self.help {
            print_usage(self.path());
            return Some(0);
        }
        if self.subc_connection_file.is_some() {
            return None;
        }
        if matches!(self.path(), "backups" | "cache") && self.args.is_empty() {
            print_usage(self.path());
            return Some(0);
        }
        if let Err(error) = self.validate() {
            self.report_error(error, true);
            return Some(self.level.code);
        }
        None
    }

    fn validate(&self) -> Result<(), String> {
        // The Windows launch helpers receive one request on their inherited stdin.
        #[cfg(windows)]
        if self.path() == "sandbox-launch"
            && (self.args == ["--mxc-stdin"] || self.args == ["--host-stdin"])
        {
            return Ok(());
        }
        let mut args = self.args.iter().take_while(|arg| {
            self.level.operands != Operand::SandboxTarget || arg.as_os_str() != "--"
        });
        let version = self.version_requested();
        // A flag-shaped token cannot be a separate option value. Check it before
        // a missing or invalid value can hide the unknown option that was typed.
        for arg in args.clone().filter(|arg| looks_like_option(arg)) {
            if version && is_version(arg) {
                continue;
            }
            let raw = arg.to_string_lossy();
            if self.level.option(&raw).is_none() {
                return Err(format!(
                    "{}: unknown option '{}'",
                    self.level.name(),
                    raw.escape_debug()
                ));
            }
        }
        // The doctor/v1 parser owns argument order and protocol diagnostics.
        if version || self.is_doctor() {
            return Ok(());
        }
        let mut operands = usize::from(self.inline_selector.is_some());
        if self.inline_selector == Some("") {
            return Err("--subc needs a connection file".into());
        }
        let mut seen = Vec::new();
        while let Some(arg) = args.next() {
            let raw = arg.to_string_lossy();
            if let Some(option) = self.level.option(&raw) {
                if matches!(self.path(), "cache clean-old" | "cache clean-local-model")
                    && seen.contains(&option.names[0])
                {
                    return Err(format!("'{raw}' was given more than once"));
                }
                seen.push(option.names[0]);
                if option.value.is_some() && !raw.contains('=') {
                    match args.next() {
                        Some(value) if !looks_like_option(value) => {}
                        Some(value) => {
                            return Err(format!(
                                "{raw} needs a value, got '{}'",
                                value.to_string_lossy()
                            ))
                        }
                        None => return Err(format!("{raw} needs a value")),
                    }
                }
            } else {
                match self.level.operands {
                    Operand::One(_) if operands == 0 && !arg.is_empty() => operands += 1,
                    Operand::Roots => {}
                    _ if self.path() == "index" => return Err(format!("index is a bare snapshot operation and accepts no root or index filter flags (unexpected argument: {raw})")),
                    _ if self.level.children().next().is_some() => return Err(format!("{}: unknown command '{}'", self.level.name(), raw.escape_debug())),
                    _ => return Err(format!("{}: unexpected argument '{raw}'", self.level.name())),
                }
            }
        }
        if let Operand::One(name) = self.level.operands {
            if operands == 0 {
                return Err(format!("{name} needs a value"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn mxc_and_host_launcher_handoffs_pass_cli_preflight() {
        for flag in ["--mxc-stdin", "--host-stdin"] {
            let args = [OsString::from("sandbox-launch"), OsString::from(flag)];
            assert_eq!(Invocation::parse(&args).early_exit(), None);
        }
    }

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn native_version_precedes_daemon_attach_and_structural_validation() {
        for flag in ["--version", "-V"] {
            for args in [
                &[flag][..],
                &["--subc", "connection.json", flag],
                &["--subc=connection.json", flag],
                &["launcher-arg", "--subc=connection.json", flag],
                &["warmup", "--root", flag],
                &["cache", "unknown-subcommand", flag],
            ] {
                let args = os_args(args);
                let invocation = Invocation::parse(&args);
                assert!(invocation.version_requested(), "{args:?}");
                assert_eq!(invocation.early_exit(), None, "{args:?}");
            }
        }
    }

    #[test]
    fn native_version_does_not_override_help_or_hide_unknown_options() {
        let args = os_args(&["--subc", "connection.json", "-V", "-h"]);
        assert_eq!(Invocation::parse(&args).early_exit(), Some(0));

        for args in [
            &["--version", "--stray"][..],
            &["warmup", "--root", "-V", "--stray"],
        ] {
            let args = os_args(args);
            let invocation = Invocation::parse(&args);
            assert!(invocation.version_requested());
            assert!(invocation
                .validate()
                .unwrap_err()
                .ends_with("unknown option '--stray'"));
        }
    }

    #[test]
    fn native_version_does_not_consume_sandbox_target_flags() {
        let args = os_args(&["sandbox-launch", "--", "target", "--version"]);
        let invocation = Invocation::parse(&args);
        assert!(!invocation.version_requested());
        assert_eq!(invocation.early_exit(), None);
    }
}
