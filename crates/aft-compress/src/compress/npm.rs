use crate::compress::generic::GenericCompressor;
use crate::compress::{CompressionResult, Compressor, Specificity};

pub struct NpmCompressor;

impl Compressor for NpmCompressor {
    fn specificity(&self) -> Specificity {
        Specificity::PackageManager
    }

    fn matches(&self, command: &str) -> bool {
        command
            .split_whitespace()
            .next()
            .is_some_and(|head| head == "npm")
    }

    fn compress_with_exit_code(
        &self,
        command: &str,
        output: &str,
        _exit_code: Option<i64>,
    ) -> CompressionResult {
        match npm_subcommand(command).as_deref() {
            Some("install" | "i" | "ci") => compress_install(output).into(),
            Some("run" | "test") => GenericCompressor::compress_output(output).into(),
            Some("audit") => compress_audit(output).into(),
            Some("publish") => compress_install(output).into(),
            _ => GenericCompressor::compress_output(output).into(),
        }
    }
}

/// Known npm subcommands. Same rationale as bun.rs::BUN_SUBCOMMANDS —
/// using a whitelist instead of "first non-flag" avoids returning flag
/// values like `--prefix <dir>` as the subcommand for command lines
/// such as `npm --prefix packages/foo install`.
const NPM_SUBCOMMANDS: &[&str] = &[
    "install",
    "i",
    "ci",
    "uninstall",
    "remove",
    "rm",
    "update",
    "up",
    "audit",
    "outdated",
    "publish",
    "pack",
    "run",
    "run-script",
    "test",
    "t",
    "start",
    "stop",
    "restart",
    "exec",
    "x",
    "init",
    "create",
    "build",
    "link",
    "unlink",
    "view",
    "info",
    "show",
    "config",
    "help",
    "version",
    "search",
    "ls",
    "list",
    "ping",
    "whoami",
    "login",
    "logout",
    "dedupe",
    "dist-tag",
    "team",
    "owner",
    "doctor",
    "fund",
    "explain",
    "diff",
    "rebuild",
    "deprecate",
    "hook",
    "org",
    "profile",
    "set-script",
    "pkg",
];

fn npm_subcommand(command: &str) -> Option<String> {
    command
        .split_whitespace()
        .skip_while(|token| *token != "npm")
        .skip(1)
        .find(|token| NPM_SUBCOMMANDS.contains(token))
        .map(ToString::to_string)
}

fn compress_install(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let has_audit = lines
        .iter()
        .any(|line| line.trim_start().starts_with("audited "));
    let has_final_summary = lines.iter().any(|line| is_final_summary(line));
    let tail_start = lines.len().saturating_sub(5);
    let mut result = Vec::new();
    let mut deprecated_seen = 0usize;
    let mut deprecated_omitted = 0usize;

    for (index, line) in lines.iter().enumerate() {
        if is_npm_progress(line) {
            continue;
        }
        if is_npm_deprecation(line) {
            deprecated_seen += 1;
            if deprecated_seen <= 5 {
                result.push((*line).to_string());
            } else {
                deprecated_omitted += 1;
            }
            continue;
        }
        if has_audit && has_final_summary && line.trim_start().starts_with("added ") {
            continue;
        }
        if index >= tail_start
            || npm_warning(line).is_some()
            || line.trim_start().starts_with("npm ERR!")
            || is_final_summary(line)
        {
            result.push((*line).to_string());
        }
    }

    if deprecated_omitted > 0 {
        insert_after_deprecations(
            &mut result,
            format!("... and {deprecated_omitted} more deprecation warnings"),
        );
    }

    trim_trailing_lines(&result.join("\n"))
}

fn is_npm_progress(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("npm http fetch")
        || trimmed.starts_with("npm timing")
        || trimmed.starts_with("npm verb")
}

/// The text of an npm warning. npm 10 and later write `npm warn`, older ones
/// `npm WARN`.
fn npm_warning(line: &str) -> Option<&str> {
    let (prefix, text) = line.trim_start().split_at_checked("npm warn".len())?;
    (prefix.eq_ignore_ascii_case("npm warn") && text.starts_with(' ')).then(|| text.trim_start())
}

fn is_npm_deprecation(line: &str) -> bool {
    npm_warning(line).is_some_and(|text| text.starts_with("deprecated "))
}

fn is_final_summary(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("audited ")
        || trimmed.starts_with("found ")
        || trimmed.contains(" vulnerabilities")
        || trimmed.contains(" packages are looking for funding")
        || trimmed.starts_with("published ")
        || trimmed.starts_with("+ ")
}

fn insert_after_deprecations(result: &mut Vec<String>, summary: String) {
    let position = result
        .iter()
        .rposition(|line| is_npm_deprecation(line))
        .map_or(0, |index| index + 1);
    result.insert(position, summary);
}

fn compress_audit(output: &str) -> String {
    let mut result = Vec::new();
    let mut vulnerabilities = 0usize;
    let mut omitted = 0usize;

    for line in output.lines() {
        if is_audit_vulnerability_line(line) {
            vulnerabilities += 1;
            if vulnerabilities <= 10 {
                result.push(line.to_string());
            } else {
                omitted += 1;
            }
            continue;
        }
        if is_audit_summary(line) || vulnerabilities <= 10 {
            result.push(line.to_string());
        }
    }

    if omitted > 0 {
        result.push(format!("... and {omitted} more vulnerabilities"));
    }

    trim_trailing_lines(&result.join("\n"))
}

fn is_audit_vulnerability_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("VULN ") || trimmed.starts_with("# ") && trimmed.contains(" - ")
}

fn is_audit_summary(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("found ")
        || trimmed.starts_with("npm audit fix")
        || trimmed.contains(" vulnerabilities")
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
    fn install_keeps_every_warning_and_caps_deprecations_in_either_case() {
        // `npm install` of npm 11.13.0. The package names and texts of the two
        // deprecation notices are shortened.
        let output = "npm warn EBADENGINE Unsupported engine {\nnpm warn EBADENGINE   package: 'demo@1.0.0',\nnpm warn EBADENGINE   required: { node: '>=99' },\nnpm warn EBADENGINE   current: { node: 'v24.16.0', npm: '11.13.0' }\nnpm warn EBADENGINE }\nnpm warn deprecated glob@7.2.3: Old versions of glob are not supported\nnpm warn deprecated inflight@1.0.6: This module is not supported, and leaks memory.\n\nadded 13 packages, and audited 14 packages in 6s\n\n1 package is looking for funding\n  run `npm fund` for details\n\nfound 0 vulnerabilities\n";
        let warnings = &output[..output.find("\n\nadded").unwrap()];

        let compressed = NpmCompressor.compress("npm install", output);
        assert!(compressed.starts_with(warnings), "{compressed}");

        // The same warnings as npm 9 wrote them.
        let older = output.replace("npm warn", "npm WARN");
        let compressed = NpmCompressor.compress("npm install", &older);
        assert!(
            compressed.starts_with(&warnings.replace("npm warn", "npm WARN")),
            "{compressed}"
        );

        let many: String = (0..8)
            .map(|index| format!("npm warn deprecated package-{index}@1.0.0: use another\n"))
            .collect();
        let compressed = NpmCompressor.compress("npm install", &format!("{many}{output}"));
        assert!(
            compressed.contains(
                "package-4@1.0.0: use another\n... and 5 more deprecation warnings\nnpm warn EBADENGINE"
            ),
            "{compressed}"
        );
        assert!(!compressed.contains("package-5@1.0.0"), "{compressed}");
    }
}
