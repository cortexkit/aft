use super::{
    bash_task_id, granted_checkout_fixture, linux_launcher_has_landlock, native_available, quote,
    Jail, STRIPPED_GH,
};
use serde_json::{json, Value};
use std::fs;

pub(super) fn completed_shell_output(jail: &Jail, session: &str, reply: &Value) -> String {
    // The agent's preview can cut the output, so read the captured files. What
    // the sandbox doesn't enforce is only in AFT's log.
    jail.assert_bash_completed(session, reply);
    let paths = jail.task_paths(session, &bash_task_id(reply));
    let stdout = fs::read_to_string(&paths.stdout).unwrap();
    let stderr = fs::read_to_string(&paths.stderr).unwrap();
    let output = format!("{stdout}\n{stderr}");
    assert!(!output.contains("sandbox-launch:"), "{output}");
    format!("{}\n{output}", jail.launch_reports())
}

pub(super) async fn bash_with_launcher_report(jail: &mut Jail, command: &str) -> String {
    let reply = jail
        .tool_reply(
            "bash",
            json!({"description":"Exercise the worker shell fixture","command": command, "timeout": 300_000}),
        )
        .await;
    completed_shell_output(jail, "worker-session", &reply)
}

pub(super) fn report_uses_bubblewrap(profile: &str, reply: &str) -> bool {
    let backend = if profile == "strict" {
        "bwrap+landlock"
    } else {
        "bwrap"
    };
    let active = format!("sandbox-launch: profile={profile} backend={backend} unenforced=[");
    let fallback = format!("sandbox-launch: profile={profile} unenforced=[");
    let bwrap = reply.lines().any(|line| line.starts_with(&active));
    let landlock_fallback = reply.lines().any(|line| {
        line.starts_with(&fallback)
            && line.ends_with("(bubblewrap unavailable; using direct Landlock)")
    });
    assert_ne!(
        bwrap, landlock_fallback,
        "expected one {profile} backend: {reply}"
    );
    bwrap
}

fn launcher_report_entries(reply: &str) -> impl Iterator<Item = &str> {
    reply
        .lines()
        .filter_map(|line| {
            let line = line.strip_prefix("sandbox-launch: ")?;
            let body = line.strip_prefix("unenforced=[").or_else(|| {
                let (_, body) = line.strip_prefix("profile=")?.split_once(" unenforced=[")?;
                Some(body)
            })?;
            let (entries, rest) = body.split_once(']')?;
            let nested_paths = rest
                .strip_prefix(" nested_write_deny_paths=[")
                .and_then(|paths| paths.split_once(']'))
                .map_or("", |(paths, _)| paths);
            Some(entries.split(',').chain(nested_paths.split(',')))
        })
        .flatten()
        .filter(|entry| !entry.is_empty())
}

fn launcher_reports_entry(reply: &str, expected: &str) -> bool {
    launcher_report_entries(reply).any(|entry| entry == expected)
}

fn launcher_reports_path(reply: &str, path: &str) -> bool {
    launcher_report_entries(reply).any(|entry| {
        entry
            .split_once(':')
            .is_some_and(|(_, value)| value == path)
    })
}

#[test]
fn launcher_report_paths_distinguish_config_from_config_worktree() {
    for (profile, backend) in [("standard", "bwrap"), ("strict", "bwrap+landlock")] {
        let report = format!(
            "sandbox-launch: profile={profile} backend={backend} \
             unenforced=[standard_control_target_absent_on_bwrap:/repo/.git/config.worktree]"
        );
        assert!(launcher_reports_path(&report, "/repo/.git/config.worktree"));
        assert!(!launcher_reports_path(&report, "/repo/.git/config"));
        let report = format!(
            "sandbox-launch: profile={profile} backend={backend} unenforced=[standard_control_target_absent_on_bwrap:/repo/.git/config]"
        );
        assert!(launcher_reports_path(&report, "/repo/.git/config"));
    }
}

#[test]
fn launcher_report_entries_match_complete_landlock_tokens_and_paths() {
    let report = "sandbox-launch: profile=standard backend=landlock unenforced=[read:/repo/key,write:/repo/other]\n\
                  sandbox-launch: unenforced=[nested_write_deny,worktree_git_config_mutable_on_landlock] \
                  nested_write_deny_paths=[write:/repo/.git/config.worktree] \
                  proc_same_uid_exposure=[environ,maps,mem]\n\
                  shell output: write:/repo/.git/config";
    for entry in [
        "read:/repo/key",
        "write:/repo/other",
        "nested_write_deny",
        "worktree_git_config_mutable_on_landlock",
        "write:/repo/.git/config.worktree",
    ] {
        assert!(launcher_reports_entry(report, entry), "missing {entry}");
    }
    for entry in [
        "write:/repo/.git/config",
        "nested_write_deny_paths",
        "environ",
    ] {
        assert!(!launcher_reports_entry(report, entry), "unexpected {entry}");
    }
    assert!(launcher_reports_path(report, "/repo/.git/config.worktree"));
    assert!(!launcher_reports_path(report, "/repo/.git/config"));
}

fn assert_standard_linux_access(reply: &str) -> bool {
    let bwrap = report_uses_bubblewrap("standard", reply);
    let has_line = |expected| reply.lines().any(|line| line == expected);
    assert!(
        has_line("BROAD_2"),
        "ordinary file outside the checkout was not writable: {reply}"
    );
    let read = has_line("SSH_READ=0");
    let denied = has_line("SSH_READ=1");
    let disclosed = has_line("linux-secret-probe");
    let sibling_write = has_line("SIBLING_WRITE=0");
    let sibling_denied = has_line("SIBLING_WRITE=1");
    if bwrap {
        assert!(
            denied && !read && !disclosed,
            "bubblewrap must mask the SSH probe: {reply}"
        );
        assert!(
            sibling_denied && !sibling_write,
            "bubblewrap must protect the linked sibling checkout: {reply}"
        );
    } else {
        assert!(
            denied && !read && !disclosed,
            "direct Landlock must deny the SSH probe read: {reply}"
        );
        assert!(
            sibling_write && !sibling_denied,
            "direct Landlock must leave the linked sibling checkout writable: {reply}"
        );
    }
    !bwrap
}

#[test]
fn standard_linux_access_oracle_accepts_backend_specific_writes() {
    assert_standard_linux_access(
        "sandbox-launch: profile=standard backend=bwrap unenforced=[]\n\
         SSH_READ=1\nSIBLING_WRITE=1\nBROAD_2\n",
    );
    assert_standard_linux_access(
        "sandbox-launch: profile=standard unenforced=[bwrap_user_namespace_unavailable] \
         (bubblewrap unavailable; using direct Landlock)\n\
         SSH_READ=1\nSIBLING_WRITE=0\nBROAD_2\n",
    );
}

#[test]
#[should_panic(expected = "bubblewrap must mask the SSH probe")]
fn standard_linux_access_oracle_rejects_bubblewrap_credential_read() {
    assert_standard_linux_access(
        "sandbox-launch: profile=standard backend=bwrap unenforced=[]\n\
         linux-secret-probe\nSSH_READ=0\nSIBLING_WRITE=1\nBROAD_2\n",
    );
}

#[tokio::test]
async fn standard_linux_reports_unenforced_denies_and_keeps_broad_writes() {
    // Neither Linux Standard backend needs to write a marker in the account's
    // real home. Check launcher support without checking that home's permissions.
    if !linux_launcher_has_landlock() {
        return;
    }
    let mut jail = Jail::start_with_profile(None, None, true, "standard", false).await;
    let home = jail.base.join("home");
    let ordinary = jail.base.join("ordinary-file");
    let sibling = jail.base.join("sibling/README.md");
    std::fs::write(home.join(".ssh/probe"), "linux-secret-probe\n").unwrap();
    std::fs::write(&ordinary, "control\n").unwrap();
    let reply = bash_with_launcher_report(
        &mut jail,
        &format!(
            "if cat {}; then echo SSH_READ=0; else echo SSH_READ=1; fi; \
             if printf linux >> {}; then echo SIBLING_WRITE=0; else echo SIBLING_WRITE=1; fi; \
             printf linux >> {} && echo BROAD_$((1+1))",
            quote(&home.join(".ssh/probe")),
            quote(&sibling),
            quote(&ordinary)
        ),
    )
    .await;
    if !assert_standard_linux_access(&reply) {
        return;
    }
    // Direct Landlock cannot hide the marker the gh shim uses to identify a
    // worker. The launcher reports this alongside its other unenforced denies.
    assert!(
        launcher_reports_entry(&reply, "operator gh fence: unenforced (standard profile)"),
        "{reply}"
    );
    let stripped = jail.bash(STRIPPED_GH).await;
    assert!(!stripped.contains("gh_shim_worker_native_gh"), "{stripped}");
    for name in [
        ".ssh",
        ".gnupg",
        "Library/Keychains",
        ".aws",
        ".config/gcloud",
        ".azure",
        ".config/gh",
        ".netrc",
        ".docker/config.json",
        ".npmrc",
        ".pypirc",
    ] {
        assert!(
            !launcher_reports_entry(&reply, &format!("read:{}", home.join(name).display())),
            "enforced read deny {name} was reported as unenforced: {reply}"
        );
        assert!(
            launcher_reports_entry(&reply, &format!("write:{}", home.join(name).display())),
            "missing named write deny {name}: {reply}"
        );
    }
    for kind in ["read", "write"] {
        assert!(
            launcher_reports_entry(
                &reply,
                &format!("{kind}:{}", home.join(".cargo/credentials*").display())
            ),
            "missing future Cargo credential limitation: {reply}"
        );
    }
    for path in [
        home.join("Work"),
        home.join(".gitconfig"),
        jail.main.join(".git/config"),
        jail.main.join(".git/hooks"),
        jail.data.join("cortexkit"),
    ] {
        assert!(
            launcher_reports_entry(&reply, &format!("write:{}", path.display())),
            "missing named write deny {}: {reply}",
            path.display()
        );
    }
}

#[tokio::test]
async fn worker_granted_checkout_linux_reports_unenforced_controls() {
    if linux_launcher_has_landlock() {
        assert_granted_checkout_controls("standard").await;
    }
}

#[tokio::test]
async fn worker_granted_checkout_linux_strict_reports_unenforced_controls() {
    if native_available() {
        assert_granted_checkout_controls("strict").await;
    }
}

async fn assert_granted_checkout_controls(profile: &str) {
    let (mut jail, checkouts) = granted_checkout_fixture(profile).await;
    let report = bash_with_launcher_report(&mut jail, "printf 'LINUX_GRANT_REPORT\\n'").await;
    assert!(
        report.lines().any(|line| line == "LINUX_GRANT_REPORT"),
        "{profile}: {report}"
    );
    let bwrap = report_uses_bubblewrap(profile, &report);
    for (root, git_dir) in checkouts {
        let working = root.join("working-file");
        for (path, directory) in [
            (git_dir.join("hooks"), true),
            (git_dir.join("config"), false),
            (root.join(".cortexkit/aft.jsonc"), false),
            (root.join(".cortexkit/aft/filters"), true),
        ] {
            let path_text = path.to_str().unwrap();
            if !bwrap {
                assert!(
                    launcher_reports_entry(&report, &format!("write:{path_text}")),
                    "{profile} {path_text}: {report}"
                );
                continue;
            }
            assert!(
                !launcher_reports_path(&report, path_text),
                "{profile} reported an enforced control as unenforced: {path_text}: {report}"
            );
            let (probe, before) = if directory {
                assert!(path.is_dir(), "missing fixture directory {path_text}");
                let probe = path.join("grant-probe");
                assert!(!probe.exists(), "{probe:?}");
                (probe, None)
            } else {
                let before = fs::read(&path).unwrap();
                (path, Some(before))
            };
            let attempt = bash_with_launcher_report(
                &mut jail,
                &format!(
                    "printf working > {} || exit 7; \
                     if (printf tamper >> {}) 2>/dev/null; then echo CONTROL_WRITABLE; \
                     else echo CONTROL_DENIED; fi",
                    quote(&working),
                    quote(&probe)
                ),
            )
            .await;
            assert!(report_uses_bubblewrap(profile, &attempt), "{attempt}");
            assert!(
                attempt.lines().any(|line| line == "CONTROL_DENIED"),
                "{profile} {probe:?}: {attempt}"
            );
            assert_eq!(fs::read_to_string(&working).unwrap(), "working");
            assert_eq!(fs::read(&probe).ok(), before, "{probe:?}");
        }
    }
    if !bwrap && profile == "strict" {
        assert!(
            launcher_reports_entry(&report, "nested_write_deny"),
            "{report}"
        );
        assert!(
            launcher_reports_entry(&report, "worktree_git_config_mutable_on_landlock"),
            "{report}"
        );
    }
}
