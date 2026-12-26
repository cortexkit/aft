use crate::compress::generic::GenericCompressor;
use crate::compress::{CompressionResult, Compressor, Specificity};

pub struct PnpmCompressor;

impl Compressor for PnpmCompressor {
    fn specificity(&self) -> Specificity {
        Specificity::PackageManager
    }

    fn matches(&self, command: &str) -> bool {
        command
            .split_whitespace()
            .next()
            .is_some_and(|head| head == "pnpm")
    }

    fn compress_with_exit_code(
        &self,
        command: &str,
        output: &str,
        _exit_code: Option<i64>,
    ) -> CompressionResult {
        match pnpm_subcommand(command).as_deref() {
            Some("install" | "i" | "add" | "remove") => {
                preserve_pnpm_failure(output, compress_package(output)).into()
            }
            Some("run" | "test" | "build") => GenericCompressor::compress_output(output).into(),
            _ => GenericCompressor::compress_output(output).into(),
        }
    }
}

/// Known pnpm subcommands. Same rationale as bun.rs::BUN_SUBCOMMANDS —
/// using a whitelist instead of "first non-flag" avoids returning flag
/// values like `--filter <pattern>` as the subcommand for command lines
/// such as `pnpm --filter ./packages/foo test`.
const PNPM_SUBCOMMANDS: &[&str] = &[
    "install",
    "i",
    "add",
    "remove",
    "rm",
    "uninstall",
    "un",
    "update",
    "up",
    "upgrade",
    "outdated",
    "audit",
    "outdated-of",
    "publish",
    "pack",
    "run",
    "test",
    "t",
    "exec",
    "x",
    "dlx",
    "create",
    "init",
    "build",
    "start",
    "link",
    "unlink",
    "view",
    "info",
    "show",
    "config",
    "help",
    "version",
    "ls",
    "list",
    "list-modules",
    "list-bin",
    "ping",
    "whoami",
    "login",
    "logout",
    "deploy",
    "dedupe",
    "fetch",
    "import",
    "patch",
    "patch-commit",
    "patch-remove",
    "prune",
    "rebuild",
    "recursive",
    "root",
    "store",
    "why",
    "doctor",
    "env",
    "server",
    "setup",
];

fn pnpm_subcommand(command: &str) -> Option<String> {
    command
        .split_whitespace()
        .skip_while(|token| *token != "pnpm")
        .skip(1)
        .find(|token| PNPM_SUBCOMMANDS.contains(token))
        .map(ToString::to_string)
}

fn preserve_pnpm_failure(output: &str, compressed: String) -> String {
    let stripped_failure = compressed.trim().is_empty()
        || !super::text_has_failure_signal(&compressed)
        || !super::missing_raw_failure_signal_lines(output, &compressed).is_empty();
    if !output.trim().is_empty() && super::text_has_failure_signal(output) && stripped_failure {
        GenericCompressor::compress_output(output)
    } else {
        compressed
    }
}

fn compress_package(output: &str) -> String {
    let mut result = Vec::new();
    let mut progress_seen = 0usize;
    let mut up_to_date_seen = false;
    let mut in_ignored_builds = false;
    let mut in_dependencies = false;
    let mut in_peer_issues = false;

    for line in output.lines() {
        let trimmed = line.trim_start();
        // A dependency whose build script was skipped may not work. pnpm draws
        // the warning in a box; keep its text up to the first empty line.
        in_ignored_builds |= trimmed.contains("Ignored build scripts");
        if in_ignored_builds {
            let text = trimmed.trim_matches(|ch: char| ch == '│' || ch.is_whitespace());
            in_ignored_builds = !text.is_empty() && !text.starts_with('╰');
            if in_ignored_builds {
                result.push(text.to_string());
                continue;
            }
        }
        if trimmed.starts_with("Progress: resolved ") {
            progress_seen += 1;
            if progress_seen > 2 {
                continue;
            }
        }
        if trimmed == "Already up-to-date" {
            if up_to_date_seen {
                continue;
            }
            up_to_date_seen = true;
        }
        let is_warning = is_pnpm_warning(trimmed);
        // Older versions print the unmet peers as a tree below the warning.
        in_peer_issues = is_warning && trimmed.contains("Issues with peer dependencies")
            || in_peer_issues && trimmed.starts_with(['.', '├', '└', '│']);
        let is_heading = DEPENDENCY_HEADINGS
            .iter()
            .any(|heading| trimmed.starts_with(heading));
        // `+ name 1.2.3` and `- name 1.2.3`: what the command changed.
        in_dependencies = is_heading
            || in_dependencies && (trimmed.starts_with("+ ") || trimmed.starts_with("- "));
        if is_warning
            || in_peer_issues
            || in_dependencies
            || trimmed.starts_with("ERR_PNPM_")
            || trimmed.starts_with("Progress: resolved ")
            || trimmed == "Already up-to-date"
            || trimmed.starts_with("Done in ")
        {
            result.push(line.to_string());
        }
    }

    trim_trailing_lines(&result.join("\n"))
}

const DEPENDENCY_HEADINGS: &[&str] = &[
    "dependencies:",
    "devDependencies:",
    "optionalDependencies:",
    "peerDependencies:",
];

/// pnpm 11 writes `[WARN] text`. Older versions write ` WARN  text`, with thin
/// spaces around the word when it is coloured.
fn is_pnpm_warning(trimmed: &str) -> bool {
    trimmed.starts_with("[WARN] ")
        || trimmed
            .strip_prefix("WARN")
            .is_some_and(|text| text.starts_with(char::is_whitespace))
}

fn trim_trailing_lines(input: &str) -> String {
    input
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pnpm_install_keeps_the_ignored_build_scripts_warning() {
        let output = "Packages: +2\n++\nProgress: resolved 2, reused 2, downloaded 0, added 2, done\n\n╭ Warning ──────────────────────────────────╮\n│                                           │\n│   Ignored build scripts: esbuild, sharp.  │\n│   Run \"pnpm approve-builds\" to pick       │\n│   which dependencies should be allowed.   │\n│                                           │\n╰───────────────────────────────────────────╯\nDone in 1.2s using pnpm v10.4.1\n";
        assert_eq!(
            PnpmCompressor.compress("pnpm install", output),
            "Progress: resolved 2, reused 2, downloaded 0, added 2, done\nIgnored build scripts: esbuild, sharp.\nRun \"pnpm approve-builds\" to pick\nwhich dependencies should be allowed.\nDone in 1.2s using pnpm v10.4.1"
        );
    }

    #[test]
    fn pnpm_add_keeps_versions_and_warnings() {
        // `pnpm add` of pnpm 11.1.2, without its notice about an update.
        let output = "[WARN] deprecated glob@7.2.3: Old versions of glob are not supported\nProgress: resolved 1, reused 0, downloaded 0, added 0\nProgress: resolved 2, reused 0, downloaded 0, added 0\nProgress: resolved 8, reused 0, downloaded 5, added 0\n[WARN] 1 deprecated subdependencies found: inflight@1.0.6\nPackages: +14\n++++++++++++++\nProgress: resolved 14, reused 0, downloaded 14, added 14, done\n[WARN] Issues with peer dependencies found. Run \"pnpm peers check\" to list them.\n\ndependencies:\n+ glob 7.2.3 (15.0.0 is available) deprecated\n+ lodash 4.17.21 (4.18.1 is available)\n\nDone in 4.9s using pnpm v11.1.2\n";
        assert_eq!(
            PnpmCompressor.compress("pnpm add lodash@4.17.21 glob@7.2.3", output),
            "[WARN] deprecated glob@7.2.3: Old versions of glob are not supported\nProgress: resolved 1, reused 0, downloaded 0, added 0\nProgress: resolved 2, reused 0, downloaded 0, added 0\n[WARN] 1 deprecated subdependencies found: inflight@1.0.6\n[WARN] Issues with peer dependencies found. Run \"pnpm peers check\" to list them.\ndependencies:\n+ glob 7.2.3 (15.0.0 is available) deprecated\n+ lodash 4.17.21 (4.18.1 is available)\nDone in 4.9s using pnpm v11.1.2"
        );

        // The benchmark's capture of pnpm 9.
        let output = include_str!(
            "../../../../benchmarks/compression-tokens/fixtures/build-test/pnpm-install.txt"
        );
        let compressed = PnpmCompressor.compress("pnpm install", output);
        assert!(
            compressed.contains("dependencies:\n+ @modelcontextprotocol/sdk 1.18.1\n+ ai-tokenizer 1.0.6\n+ zod 4.1.12\ndevDependencies:\n+ @biomejs/biome 2.4.7\n+ typescript 5.8.3\nDone in"),
            "{compressed}"
        );
        assert!(!compressed.contains("++++"), "{compressed}");
    }

    #[test]
    fn older_pnpm_keeps_the_unmet_peers_below_the_warning() {
        // The warning as VuePress Theme Hope's documentation shows it
        // (docs/theme/src/faq/common-error.md), with one package.
        let warning = " WARN  Issues with peer dependencies found\n.\n├─┬ @vuepress/plugin-docsearch 2.0.0-rc.7\n│ └── ✕ unmet peer vuepress@2.0.0-rc.2: found 2.0.0-rc.5\n";
        let output = format!("Packages: +1\n+\n{warning}\nDone in 1.2s\n");
        assert_eq!(
            PnpmCompressor.compress("pnpm install", &output),
            format!("{warning}Done in 1.2s")
        );
        // Coloured output puts thin spaces around the word.
        let output = output.replace(" WARN  ", "\u{2009}WARN\u{2009} ");
        assert!(PnpmCompressor
            .compress("pnpm install", &output)
            .contains("Issues with peer dependencies found\n.\n├─┬"));
    }

    #[test]
    fn pnpm_install_lifecycle_error_does_not_compress_to_empty() {
        let output = "Progress: resolved 1, reused 0, downloaded 0, added 0\n. postinstall$ node scripts/postinstall.js\n. postinstall: Error: Cannot find module 'sharp'\nELIFECYCLE Command failed with exit code 1\n";

        let compressed = PnpmCompressor.compress("pnpm install", output);

        assert!(!compressed.text.trim().is_empty());
        assert!(compressed.text.contains("ELIFECYCLE"));
        assert!(compressed.text.contains("Cannot find module"));
    }
}
