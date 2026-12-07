use std::collections::HashMap;
use std::path::Path;

use aft_base::log_redact::aft_redactor;
use aft_base::path_identity::normalize_path;
use aft_lsp_install::validate::LOCK_TIMEOUT_REASON;

use super::schedule::{Outcome, Server};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Failed,
    Skipped,
    PolicySkip,
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_lsp_install::{github::GithubOutcome, npm_run::NpmOutcome};

    #[test]
    fn warn_once_per_root_server_and_outcome_until_it_changes() {
        let a = Path::new("/project/a");
        let b = Path::new("/project/b");
        let mut a_warnings = Warnings::default();
        let mut b_warnings = Warnings::default();
        let download = Outcome::from(GithubOutcome::Failed {
            retry_at: None,
            reason: "download failed: HTTP 502".into(),
        });
        let npm = Outcome::from(NpmOutcome::Failed {
            retry_at: None,
            reason: "npm install exited with status 1".into(),
        });
        let grace = Outcome::from(GithubOutcome::Skipped {
            reason: "all releases are within the 7-day grace window".into(),
        });
        let no_npm = Outcome::from(NpmOutcome::Skipped {
            reason: "npm not found".into(),
        });
        let termination = Outcome::from(NpmOutcome::TerminationUnconfirmed {
            reason: "could not confirm npm process termination",
        });

        let (_, lines) = crate::logging::capture_log_lines(|| {
            for _ in 0..2 {
                a_warnings.outcome(a, "clangd", &download);
                b_warnings.outcome(b, "clangd", &download);
                a_warnings.outcome(a, "texlab", &download);
                a_warnings.outcome(a, "python", &npm);
                a_warnings.outcome(a, "vue", &no_npm);
                a_warnings.outcome(a, "svelte", &termination);
                a_warnings.outcome(a, "astro", &Outcome::Busy);
                a_warnings.lock_timeout(a, "biome");
            }
            for _ in 0..2 {
                a_warnings.outcome(a, "clangd", &grace);
            }
            a_warnings.outcome(a, "clangd", &download);
            a_warnings.outcome(a, "clangd", &Outcome::Cancelled);
            a_warnings.outcome(a, "clangd", &download);
            a_warnings.outcome(a, "clangd", &Outcome::Success(None));
            a_warnings.outcome(a, "clangd", &download);
        });
        // The log shows each root the way AFT displays paths, which on Windows
        // uses backslashes; build the expected text the same way.
        let shown = |path: &Path| format!("{:?}", normalize_path(path).to_string_lossy());
        let expected = [
            r#"WARN [lsp] install failed server=clangd root="/project/a" reason="download failed: HTTP 502""#,
            r#"WARN [lsp] install failed server=clangd root="/project/b" reason="download failed: HTTP 502""#,
            r#"WARN [lsp] install failed server=texlab root="/project/a" reason="download failed: HTTP 502""#,
            r#"WARN [lsp] install failed server=python root="/project/a" reason="npm install exited with status 1""#,
            r#"WARN [lsp] install skipped server=vue root="/project/a" reason="npm not found""#,
            r#"WARN [lsp] install failed server=svelte root="/project/a" reason="could not confirm npm process termination""#,
            r#"WARN [lsp] install skipped server=astro root="/project/a" reason="install lock contended""#,
            r#"WARN [lsp] install skipped server=biome root="/project/a" reason="install lock held by another process for 10 minutes""#,
            r#"WARN [lsp] install skipped server=clangd root="/project/a" reason="all releases are within the 7-day grace window""#,
            r#"WARN [lsp] install failed server=clangd root="/project/a" reason="download failed: HTTP 502""#,
            r#"WARN [lsp] install failed server=clangd root="/project/a" reason="download failed: HTTP 502""#,
        ]
        .map(|line| {
            line.replace(r#""/project/a""#, &shown(a))
                .replace(r#""/project/b""#, &shown(b))
        });
        assert_eq!(lines, expected);
    }

    #[test]
    fn warn_redacts_credentials_and_keeps_each_record_on_one_line() {
        let (_, lines) = crate::logging::capture_log_lines(|| {
            Warnings::default().outcome(
                Path::new("root\nsubdir"),
                "clangd",
                &Outcome::Failed(
                    None,
                    "download failed\nhttps://host.test/?token=hidden-value".into(),
                ),
            );
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].contains(['\n', '\r']), "{lines:?}");
        assert!(!lines[0].contains("hidden-value"), "{lines:?}");
        assert!(lines[0].contains("download failed"), "{lines:?}");
    }
}

#[derive(Default)]
pub(super) struct Warnings(HashMap<Server, (Kind, String)>);

impl Warnings {
    pub fn retain(&mut self, relevant: impl Fn(Server) -> bool) {
        self.0.retain(|&server, _| relevant(server));
    }

    pub fn policy(&mut self, root: &Path, server: Server, reason: Option<&str>) {
        if let Some(reason) = reason {
            self.warn(root, server, Kind::PolicySkip, reason);
        } else if matches!(self.0.get(server), Some((Kind::PolicySkip, _))) {
            // Becoming eligible ends the policy skip. Ordinary rebinds must
            // not erase a failure just because the server is still eligible.
            self.0.remove(server);
        }
    }

    pub fn outcome(&mut self, root: &Path, server: Server, outcome: &Outcome) {
        match outcome {
            Outcome::Failed(_, reason) => self.warn(root, server, Kind::Failed, reason),
            Outcome::Skipped(reason) => self.warn(root, server, Kind::Skipped, reason),
            Outcome::TerminationUnconfirmed(reason) => {
                self.warn(root, server, Kind::Failed, reason)
            }
            Outcome::Busy => self.warn(root, server, Kind::Skipped, "install lock contended"),
            Outcome::Success(_) => {
                self.0.remove(server);
            }
            Outcome::Cancelled => {}
        }
    }

    pub fn lock_timeout(&mut self, root: &Path, server: Server) {
        self.warn(root, server, Kind::Skipped, LOCK_TIMEOUT_REASON);
    }

    fn warn(&mut self, root: &Path, server: Server, kind: Kind, reason: &str) {
        let reason = aft_redactor(reason);
        if self
            .0
            .get(server)
            .is_some_and(|(previous, text)| *previous == kind && text == reason.as_ref())
        {
            return;
        }

        let status = match kind {
            Kind::Failed => "failed",
            Kind::Skipped | Kind::PolicySkip => "skipped",
        };
        // Strip Windows verbatim prefixes for display without changing the
        // path that keys the coordinator's state.
        let root = normalize_path(root);
        aft_base::slog_warn!(
            "[lsp] install {status} server={server} root={:?} reason={:?}",
            aft_redactor(&root.to_string_lossy()).as_ref(),
            reason.as_ref(),
        );
        self.0.insert(server, (kind, reason.into_owned()));
    }
}
