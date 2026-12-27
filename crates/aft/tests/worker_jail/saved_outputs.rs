//! Tool results that a runner cut and saved whole, opened through the real
//! daemon: by `read`, by `grep` and by a sandboxed shell command.

#[cfg(target_os = "linux")]
use super::linux_launcher_has_landlock;
use super::{git, native_available, quote, Jail};
use cortexkit_role_llm_runner::saved_output;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const OTHER_SESSION: &str = "This output was saved for another part of this chat, so it can't be opened here. Run the tool again to get its output.";
const GONE: &str = "This saved output isn't there any more. Run the tool again to get its output.";
const WORKER: u16 = 1;
const HEAD: u16 = 2;
/// The harness as a runner writes it. AFT files the tasks of these sessions
/// under its own label `runner`, which the folder's name must not be made from.
const HEAD_HARNESS: &str = "broca";

async fn start(profile: &str) -> Jail {
    let mut jail = start_with(profile, true).await;
    let main = jail.main.clone();
    jail.bind_head_for_harness(main, HEAD_HARNESS).await;
    jail
}

async fn start_with(profile: &str, close_data: bool) -> Jail {
    let settings = format!(
        r#"{{"sandbox":{{"profile":{{"head":"{profile}","worker":"{profile}"}},"close_cortexkit_data":{close_data}}},"file_access":{{"outside_project":"refuse"}}}}"#
    );
    Jail::start_with_layout_and_env(None, None, true, profile, false, false, move |base, _| {
        std::fs::write(base.join("xdg/config/cortexkit/aft.jsonc"), settings).unwrap()
    })
    .await
}

fn outputs(jail: &Jail) -> PathBuf {
    jail.data.join("cortexkit").join(saved_output::FOLDER)
}

fn save(jail: &Jail, session: &str, call: &str) -> PathBuf {
    let data = jail.data.join("cortexkit");
    let harness = match session {
        "head-session" => HEAD_HARNESS,
        _ => "runner",
    };
    let folder = saved_output::folder(&data, "broca", harness, session).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(saved_output::file_name(call));
    let lines: String = (1..=40)
        .map(|line| format!("saved {session} line {line}\n"))
        .collect();
    std::fs::write(&file, lines).unwrap();
    file
}

async fn shell(jail: &mut Jail, channel: u16, command: String) -> String {
    jail.tool_reply_on_channel(
        channel,
        "bash",
        json!({"description":"Read a saved tool output", "command":command}),
    )
    .await
    .to_string()
}

fn refused(reply: &Value, sentence: &str) {
    assert_eq!(reply["isError"], true, "{reply}");
    assert!(reply.to_string().contains(sentence), "{reply}");
}

fn range(path: &Path) -> Value {
    json!({"path":path, "startLine":7, "endLine":8})
}

#[tokio::test]
async fn read_and_grep_open_a_saved_output_for_its_own_session_only() {
    let mut jail = start("standard").await;
    let own = [
        save(&jail, "worker-session", "call-1"),
        save(&jail, "head-session", "call-1"),
    ];
    for (channel, own, other, session) in [
        (WORKER, &own[0], &own[1], "worker-session"),
        (HEAD, &own[1], &own[0], "head-session"),
    ] {
        let read = jail
            .tool_reply_on_channel(channel, "read", range(own))
            .await;
        let text = read.to_string();
        assert_eq!(read["isError"], false, "{read}");
        assert!(text.contains(&format!("saved {session} line 7")), "{read}");
        assert!(!text.contains(&format!("saved {session} line 9")), "{read}");
        let found = jail
            .tool_reply_on_channel(
                channel,
                "grep",
                json!({"pattern":"line 3[0-9]", "path":own}),
            )
            .await;
        assert_eq!(found["isError"], false, "{found}");
        assert!(found
            .to_string()
            .contains(&format!("saved {session} line 35")));

        for reply in [
            jail.tool_reply_on_channel(channel, "read", range(other))
                .await,
            jail.tool_reply_on_channel(channel, "grep", json!({"pattern":"line", "path":other}))
                .await,
            jail.tool_reply_on_channel(channel, "read", json!({"path":own.parent().unwrap()}))
                .await,
        ] {
            refused(&reply, OTHER_SESSION);
        }
    }
    // A fork's call on the head's route belongs to the head.
    let fork =
        json!({"name":"read", "preset":"worker", "arguments":range(&own[1]), "fork_id":"fork-1"});
    let fork = jail.request_on_channel(HEAD, fork).await.to_string();
    assert!(fork.contains("saved head-session line 7"), "{fork}");

    std::fs::remove_file(&own[0]).unwrap();
    refused(&jail.read_file(&own[0]).await, GONE);
    let found = jail
        .tool_reply("grep", json!({"pattern":"line", "path":own[0]}))
        .await;
    refused(&found, GONE);
}

#[tokio::test]
async fn links_open_a_saved_output_only_where_they_lead() {
    use std::os::unix::fs::symlink;

    let mut jail = start("standard").await;
    let own = save(&jail, "worker-session", "call-1");
    let other = save(&jail, "head-session", "call-1");
    let private = jail.data.join("cortexkit/module/private.txt");
    std::fs::create_dir_all(private.parent().unwrap()).unwrap();
    std::fs::write(&private, "private text\n").unwrap();

    let out = own.with_file_name(saved_output::file_name("call-2"));
    symlink(&private, &out).unwrap();
    let reply = jail.read_file(&out).await;
    refused(&reply, OTHER_SESSION);

    let to_own = jail.worktree.join("to-own.txt");
    let to_other = jail.worktree.join("to-other.txt");
    symlink(&own, &to_own).unwrap();
    symlink(&other, &to_other).unwrap();
    let reply = jail.tool_reply("read", range(&to_own)).await;
    assert!(
        reply.to_string().contains("saved worker-session line 7"),
        "{reply}"
    );
    refused(&jail.read_file(&to_other).await, OTHER_SESSION);
}

#[tokio::test]
async fn nothing_changes_lists_or_finds_a_saved_output() {
    // The folder has its own rule, so it stays closed in an open data folder.
    for close_data in [true, false] {
        let mut jail = start_with("standard", close_data).await;
        // The head's project is a repository that contains the data folder.
        git(&jail.data, &["init", "-q"]);
        let own = save(&jail, "head-session", "call-1");
        let module = jail.data.join("cortexkit/module");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("module.txt"), "saved module line 1\n").unwrap();
        std::fs::write(jail.data.join("beside.txt"), "saved beside line 1\n").unwrap();
        let root = jail.data.clone();
        jail.bind_head_for_harness(root, HEAD_HARNESS).await;
        assert_closed_to_other_tools(jail, own, close_data).await;
    }
}

async fn assert_closed_to_other_tools(mut jail: Jail, own: PathBuf, close_data: bool) {
    let before = std::fs::read(&own).unwrap();
    let folder = own.parent().unwrap().to_path_buf();

    for (tool, arguments) in [
        ("write", json!({"path":own, "content":"changed"})),
        (
            "write",
            json!({"path":folder.join("new.txt"), "content":"new"}),
        ),
        (
            "edit",
            json!({"path":own, "edits":[{"oldString":"line 7\n", "newString":"changed\n"}]}),
        ),
        ("delete", json!({"files":[own]})),
        ("delete", json!({"files":[folder], "recursive":true})),
        (
            "delete",
            json!({"files":[outputs(&jail)], "recursive":true}),
        ),
        (
            "move",
            json!({"path":own, "destination":jail.data.join("moved.txt")}),
        ),
        ("glob", json!({"pattern":"*.txt", "path":folder})),
        ("outline", json!({"target":own})),
        ("search", json!({"pattern":"saved", "path":folder})),
        ("inspect", json!({"scope":folder})),
    ] {
        let reply = jail.tool_reply_on_channel(HEAD, tool, arguments).await;
        let text = reply.to_string();
        assert!(!text.contains("saved head-session line"), "{tool}: {reply}");
        if tool != "inspect" {
            assert_eq!(reply["isError"], true, "{tool}: {reply}");
        }
        assert_eq!(std::fs::read(&own).unwrap(), before, "{tool}");
    }
    assert!(!folder.join("new.txt").exists());

    for path in [jail.data.clone(), jail.data.join("cortexkit")] {
        for (tool, arguments) in [
            ("grep", json!({"pattern":"saved .* line", "path":path})),
            ("glob", json!({"pattern":"**/*.txt", "path":path})),
            ("search", json!({"pattern":"saved .* line", "path":path})),
        ] {
            let reply = jail.tool_reply_on_channel(HEAD, tool, arguments).await;
            let text = reply.to_string();
            assert!(!text.contains(saved_output::FOLDER), "{tool}: {reply}");
            assert!(!text.contains("head-session line"), "{tool}: {reply}");
            // The tool did look: it found the files around the folder.
            if path == jail.data {
                assert!(text.contains("beside.txt"), "{tool}: {reply}");
            }
            assert_eq!(text.contains("module.txt"), !close_data, "{tool}: {reply}");
        }
    }
}

#[tokio::test]
async fn a_sandboxed_command_reads_only_its_sessions_folder() {
    #[cfg(target_os = "linux")]
    if !linux_launcher_has_landlock() {
        return;
    }
    // A worker's sandbox also writes a marker file below the home folder of the
    // system account. Without it, only the head's commands can run.
    let channels = if native_available() {
        vec![HEAD, WORKER]
    } else {
        vec![HEAD]
    };
    for profile in ["standard", "strict"] {
        let mut jail = start(profile).await;
        shell(&mut jail, HEAD, "true".into()).await;
        // Without bubblewrap, Standard can't close a folder on Linux, and the
        // launcher says so. Only the reads of the own file hold then. On macOS
        // the launcher writes no such report.
        let mask = format!("mask:{}", jail.data.join("cortexkit").display());
        let hidden = !cfg!(target_os = "linux")
            || profile == "strict"
            || !jail.launch_reports().contains(&mask);
        // Nothing was saved yet: the command runs, and the parent stays closed.
        let root = outputs(&jail);
        let list = format!("printf 'RAN\\n'; ls -R {} || echo CLOSED", quote(&root));
        for &channel in &channels {
            let text = shell(&mut jail, channel, list.clone()).await;
            assert!(text.contains("RAN") && text.contains("CLOSED"), "{text}");
        }

        let own = [
            save(&jail, "worker-session", "call-1"),
            save(&jail, "head-session", "call-1"),
        ];
        for (channel, own, other, session) in [
            (WORKER, &own[0], &own[1], "worker-session"),
            (HEAD, &own[1], &own[0], "head-session"),
        ] {
            if !channels.contains(&channel) {
                continue;
            }
            let text = shell(
                &mut jail,
                channel,
                format!(
                    "sed -n 7,8p {own}; grep -c 'line 3' {own}",
                    own = quote(own)
                ),
            )
            .await;
            assert!(
                text.contains(&format!("saved {session} line 7")) && text.contains("11"),
                "{profile}: {text}"
            );

            let text = shell(
                &mut jail,
                channel,
                format!("printf 'RAN\\n'; sed -n 7,8p {}", quote(other)),
            )
            .await;
            if !hidden {
                continue;
            }
            assert!(!text.contains("line 7"), "{profile}: {text}");
            let text = shell(&mut jail, channel, list.clone()).await;
            let foreign = other.parent().unwrap().file_name().unwrap();
            assert!(
                !text.contains(foreign.to_str().unwrap()),
                "{profile}: {text}"
            );

            let before = std::fs::read(own).unwrap();
            shell(
                &mut jail,
                channel,
                format!(
                    "printf changed >> {own}; rm -f {own}; printf new > {new}",
                    own = quote(own),
                    new = quote(&own.with_file_name("new.txt")),
                ),
            )
            .await;
            assert_eq!(std::fs::read(own).unwrap(), before, "{profile}");
            assert!(!own.with_file_name("new.txt").exists(), "{profile}");
        }
    }
}
